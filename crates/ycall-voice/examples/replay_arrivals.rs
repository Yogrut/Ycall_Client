//! Offline replay of a `--dump-arrivals` trace through real JitterBuffers.
//!
//! ```text
//! cargo run --release -p ycall-voice --example replay_arrivals -- \
//!     --trace _smoke/trace-load.arrivals.csv --preset G0 --preset N0 --preset N2 \
//!     [--config "base=40,min=40,factor=1.5,smoothing=16"] \
//!     [--slot 2] [--tail-ms 2000] [--phases 0,5,10,15] [--verbose]
//! ```
//!
//! The same trace is fed to a fresh `JitterBuffer` for every config and every
//! ticker phase (default 0/5/10/15 ms); counts are the worst value over phases.
//! No server, sound card, or network is needed.

use std::path::PathBuf;
use ycall_voice::JitterConfig;
use ycall_voice::replay::{
    ReplayOptions, describe_config, parse_arrivals_file, parse_config_spec, replay_presets,
    replay_trace,
};

struct Args {
    trace: Option<PathBuf>,
    presets: Vec<String>,
    configs: Vec<String>,
    slot: Option<u8>,
    tail_ms: u64,
    phases_ms: Vec<u16>,
    verbose: bool,
    help: bool,
}

fn print_help() {
    println!(
        "用法: replay_arrivals --trace FILE.arrivals.csv [--preset G0|G2|G3|G4|G5|N0|N2|N3|N4|N5|N6|all]...\n\
        \x20      [--config \"target=hist,quantile=0.97,warmup=4,end_grace=60\"]...\n\
         \x20      [--slot N] [--tail-ms 2000] [--phases 0,5,10,15] [--verbose]\n\
         \n\
         把同一份 arrival trace 喂给不同 JitterConfig 的 JitterBuffer（虚拟时钟、无网络）。\n\
        默认只跑 G0；--preset all 跑 G0/G2/G3/G4/G5/N0/N2/N3/N4/N5/N6\n\
        （N5 = a1/b1 调参候选：q=0.95、max=120；N6 = N5 + slow=0.999；均未改默认）。\n\
         G1 是播放环水位组，不改 JitterConfig，不能用本工具判定（见计划）。"
    );
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        trace: None,
        presets: Vec::new(),
        configs: Vec::new(),
        slot: None,
        tail_ms: ReplayOptions::default().tail_ms,
        phases_ms: ReplayOptions::default().phases_ms,
        verbose: false,
        help: false,
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0usize;
    while index < raw.len() {
        let item = raw[index].as_str();
        index += 1;
        let next = |index: &mut usize, what: &str| -> Result<String, String> {
            let value = raw
                .get(*index)
                .ok_or_else(|| format!("{what} 缺少值"))?
                .clone();
            *index += 1;
            Ok(value)
        };
        match item {
            "--trace" => args.trace = Some(next(&mut index, "--trace")?.into()),
            "--preset" => args.presets.push(next(&mut index, "--preset")?),
            "--config" => args.configs.push(next(&mut index, "--config")?),
            "--slot" => {
                let value = next(&mut index, "--slot")?;
                args.slot = Some(
                    value
                        .parse::<u8>()
                        .map_err(|_| format!("--slot 需要 0..255 的整数：{value}"))?,
                );
            }
            "--tail-ms" => {
                let value = next(&mut index, "--tail-ms")?;
                args.tail_ms = value
                    .parse::<u64>()
                    .map_err(|_| format!("--tail-ms 需要整数：{value}"))?;
            }
            "--phases" => {
                let value = next(&mut index, "--phases")?;
                let mut phases = Vec::new();
                for part in value.split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    phases.push(
                        part.parse::<u16>()
                            .map_err(|_| format!("--phases 需要逗号分隔的整数：{value}"))?,
                    );
                }
                if phases.is_empty() {
                    return Err("--phases 不能为空".into());
                }
                args.phases_ms = phases;
            }
            "--verbose" => args.verbose = true,
            "--help" | "-h" => args.help = true,
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(args)
}

fn main() {
    if let Err(error) = run() {
        eprintln!("replay 失败：{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if args.help {
        print_help();
        return Ok(());
    }
    let trace_path = args.trace.ok_or("缺少 --trace FILE.arrivals.csv")?;
    let trace = parse_arrivals_file(&trace_path)?;
    let trace = trace.for_slot(args.slot);
    if trace.rows.is_empty() {
        return Err(match args.slot {
            Some(slot) => format!("trace 里没有 slot {slot} 的行"),
            None => "trace 没有数据行".to_string(),
        });
    }

    let presets = replay_presets();
    let mut entries: Vec<(String, JitterConfig)> = Vec::new();
    if args.presets.is_empty() && args.configs.is_empty() {
        entries.push(("G0".to_string(), JitterConfig::default()));
    }
    for wanted in &args.presets {
        if wanted.eq_ignore_ascii_case("all") {
            for (name, config) in &presets {
                entries.push(((*name).to_string(), config.clone()));
            }
            continue;
        }
        let found = presets
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .ok_or_else(|| {
                let names: Vec<&str> = presets.iter().map(|(name, _)| *name).collect();
                format!("未知 preset `{wanted}`（可用 {} 或 all）", names.join("/"))
            })?;
        entries.push((found.0.to_string(), found.1.clone()));
    }
    for (index, spec) in args.configs.iter().enumerate() {
        entries.push((format!("C{}", index + 1), parse_config_spec(spec)?));
    }

    let options = ReplayOptions {
        phases_ms: args.phases_ms.clone(),
        tail_ms: args.tail_ms,
    };
    println!(
        "trace: {} 行 | slots {:?} | phases {:?} ms | tail {} ms",
        trace.rows.len(),
        trace.slots(),
        options.phases_ms,
        options.tail_ms
    );
    println!(
        "{:<7} {:<52} slot | target p50 / p95 / max ms | mean / worst | late | PLC mid/tail | FEC / resync | played / overflow / decode_err | warm-up skip / late / >100 / flag | fallback max/med ms (spikes, unres)",
        "config", "jitter settings"
    );
    for (name, config) in &entries {
        let summaries = replay_trace(&trace, config, &options)?;
        for summary in &summaries {
            println!(
                "{:<7} {:<52} {:>4} | {:>4} / {:>4} / {:>4} | {:>5.1} / {:>4} | {:>5} | {:>4}/{:>4} | {:>3} / {:>5} | {:>5} / {:>5} / {:>4} | {:>4} / {:>4} / {:>4} / {:>4} | {:>4}/{:<4} ({}, {})",
                name,
                describe_config(config),
                summary.slot,
                summary.target_ms_p50,
                summary.target_ms_p95,
                summary.target_ms_max,
                summary.target_ms_mean,
                summary.target_ms_worst,
                summary.worst.late,
                summary.worst.plc_mid,
                summary.worst.plc_tail,
                summary.worst.fec,
                summary.worst.resync,
                summary.worst.played,
                summary.worst.overflow,
                summary.worst.decode_errors,
                summary.worst.warmup_skipped,
                summary.worst.warmup_late,
                summary.worst.warmup_delay_over_100ms,
                summary.worst.warmup_flagged,
                summary.spike_fallback_max_ms,
                summary.spike_fallback_median_ms,
                summary.spike_count,
                summary.spike_unresolved
            );
            if args.verbose {
                for phase in &summary.phases {
                    println!(
                        "        phase {:>2} ms: target {} / {} / {} ms (mean {:.1} / worst {}) | late {} / PLC mid {} tail {} / FEC {} / resync {} | played {} / overflow {} / decode_err {} | warm-up skip {} late {} >100 {} flag {} | fallback max {} med {} (spikes {}, unresolved {} max {} ms) | silence {} / dup {} / segments {}",
                        phase.phase_ms,
                        phase.target_ms_p50,
                        phase.target_ms_p95,
                        phase.target_ms_max,
                        phase.target_ms_mean,
                        phase.target_ms_worst,
                        phase.counts.late,
                        phase.counts.plc_mid,
                        phase.counts.plc_tail,
                        phase.counts.fec,
                        phase.counts.resync,
                        phase.counts.played,
                        phase.counts.overflow,
                        phase.counts.decode_errors,
                        phase.counts.warmup_skipped,
                        phase.counts.warmup_late,
                        phase.counts.warmup_delay_over_100ms,
                        phase.counts.warmup_flagged,
                        phase.spike_fallback_max_ms,
                        phase.spike_fallback_median_ms,
                        phase.spike_count,
                        phase.spike_unresolved,
                        phase.spike_unresolved_max_ms,
                        phase.counts.silence_ticks,
                        phase.counts.duplicates,
                        phase.counts.new_segments
                    );
                }
            }
        }
    }
    Ok(())
}
