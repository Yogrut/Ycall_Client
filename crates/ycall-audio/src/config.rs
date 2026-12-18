//! Pure device stream-configuration selection.
//!
//! Kept free of cpal types so the decision logic can be unit-tested on every
//! platform with synthetic supported-config lists.
//!
//! Selection rules:
//! 1. If the device's **default** config already runs at 48 kHz, use it as-is
//!    (keep the system mix format; no automatic conversion).
//! 2. Otherwise look at supported configs whose sample-rate range contains
//!    48 kHz and rank by sample format: **F32 > I32 > I16**. Other
//!    signed/floating formats (F64, I64, I24) are only used when none of
//!    those three is offered. 8-bit and unsigned formats (I8, U8, U16, U24,
//!    U32, U64) and unknown/DSD formats are never chosen.
//! 3. Within the same format, mono is preferred over multi-channel (previous
//!    behaviour); ties keep the first candidate in list order.
//! 4. If no acceptable 48 kHz config exists, fall back to the default config
//!    (the caller then resamples it to 48 kHz).

/// Internal pipeline rate.
pub const TARGET_RATE: u32 = 48_000;

/// Sample formats as seen in device config lists (mirrors cpal's formats).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormatKind {
    F32,
    F64,
    I32,
    I16,
    I24,
    I64,
    I8,
    U8,
    U16,
    U24,
    U32,
    U64,
    /// DSD or any future cpal format we do not know.
    Other,
}

impl SampleFormatKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::F32 => "F32",
            Self::F64 => "F64",
            Self::I32 => "I32",
            Self::I16 => "I16",
            Self::I24 => "I24",
            Self::I64 => "I64",
            Self::I8 => "I8",
            Self::U8 => "U8",
            Self::U16 => "U16",
            Self::U24 => "U24",
            Self::U32 => "U32",
            Self::U64 => "U64",
            Self::Other => "Other",
        }
    }
}

/// One entry of `supported_input_configs` / `supported_output_configs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigRange {
    pub channels: u16,
    pub min_sample_rate: u32,
    pub max_sample_rate: u32,
    pub sample_format: SampleFormatKind,
}

impl ConfigRange {
    pub fn contains_rate(&self, rate: u32) -> bool {
        self.min_sample_rate <= rate && rate <= self.max_sample_rate
    }
}

/// The device's default stream config (`default_input_config` etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultConfig {
    pub channels: u16,
    pub sample_rate: u32,
    pub sample_format: SampleFormatKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionSource {
    Default,
    /// Index into the supported-config list.
    Supported(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub source: SelectionSource,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: SampleFormatKind,
}

/// Format preference among 48 kHz-capable supported configs.
/// `None` means the format must never be chosen (8-bit / unsigned / unknown).
fn format_tier(format: SampleFormatKind) -> Option<u8> {
    use SampleFormatKind::*;
    match format {
        F32 => Some(0),
        I32 => Some(1),
        I16 => Some(2),
        // "Other formats only when there is nothing better": signed/floating
        // formats we do not rank, including 64-bit and 24-bit.
        F64 | I64 | I24 => Some(3),
        // 8-bit and unsigned formats are never chosen.
        I8 | U8 | U16 | U24 | U32 | U64 | Other => None,
    }
}

/// Mono (1 channel) before multi-channel; 0 = preferred.
fn channel_tier(channels: u16) -> u8 {
    if channels == 1 { 0 } else { 1 }
}

/// Pick the stream configuration (pure decision, see module docs).
pub fn pick_config(ranges: &[ConfigRange], default: Option<&DefaultConfig>) -> Option<Selection> {
    // 1. Default already at 48 kHz → use the system mix format as-is.
    if let Some(default) = default
        && default.sample_rate == TARGET_RATE
    {
        return Some(Selection {
            source: SelectionSource::Default,
            sample_rate: default.sample_rate,
            channels: default.channels,
            sample_format: default.sample_format,
        });
    }

    // 2. Best supported config that contains 48 kHz:
    //    format tier first, then mono preference, then list order.
    let mut best: Option<(u8, u8, usize)> = None;
    for (index, range) in ranges.iter().enumerate() {
        if !range.contains_rate(TARGET_RATE) {
            continue;
        }
        let Some(tier) = format_tier(range.sample_format) else {
            continue;
        };
        let key = (tier, channel_tier(range.channels), index);
        if best.is_none_or(|current| key < current) {
            best = Some(key);
        }
    }
    if let Some((_, _, index)) = best {
        let range = &ranges[index];
        return Some(Selection {
            source: SelectionSource::Supported(index),
            sample_rate: TARGET_RATE,
            channels: range.channels,
            sample_format: range.sample_format,
        });
    }

    // 3. Fallback: default config (caller resamples to 48 kHz).
    default.map(|default| Selection {
        source: SelectionSource::Default,
        sample_rate: default.sample_rate,
        channels: default.channels,
        sample_format: default.sample_format,
    })
}

#[cfg(test)]
mod tests {
    use super::SampleFormatKind::*;
    use super::*;

    /// A stereo 44.1–48 kHz range in the given format.
    fn range(channels: u16, format: SampleFormatKind) -> ConfigRange {
        ConfigRange {
            channels,
            min_sample_rate: 44_100,
            max_sample_rate: 48_000,
            sample_format: format,
        }
    }

    fn default_44(format: SampleFormatKind) -> DefaultConfig {
        DefaultConfig {
            channels: 2,
            sample_rate: 44_100,
            sample_format: format,
        }
    }

    #[test]
    fn default_48000_is_used_as_is_even_when_supported_offers_f32() {
        let ranges = [range(2, F32), range(1, I16)];
        let default = DefaultConfig {
            channels: 2,
            sample_rate: 48_000,
            sample_format: I16,
        };
        let chosen = pick_config(&ranges, Some(&default)).unwrap();
        assert_eq!(chosen.source, SelectionSource::Default);
        assert_eq!(chosen.sample_rate, 48_000);
        assert_eq!(chosen.channels, 2);
        assert_eq!(chosen.sample_format, I16);
    }

    #[test]
    fn format_priority_is_f32_then_i32_then_i16_regardless_of_list_order() {
        let orders = [
            vec![range(2, U8), range(2, I16), range(2, F32)],
            vec![range(2, F32), range(2, I16), range(2, U8)],
            vec![range(2, I16), range(2, U8), range(2, F32)],
            vec![range(2, I16), range(2, I32), range(2, F32)],
            vec![range(2, F32), range(2, I32), range(2, I16)],
            vec![range(2, I32), range(2, F32)],
        ];
        for ranges in orders {
            let chosen = pick_config(&ranges, Some(&default_44(F32))).unwrap();
            assert_eq!(
                chosen.sample_format, F32,
                "F32 must win for ranges {ranges:?}"
            );
            assert_eq!(chosen.sample_rate, 48_000);
        }

        // I32 beats I16; I16 beats the "other format" tier (F64).
        let chosen = pick_config(&[range(2, I16), range(2, I32)], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.sample_format, I32);
        let chosen = pick_config(
            &[range(2, F64), range(2, I16), range(2, U8)],
            Some(&default_44(F32)),
        )
        .unwrap();
        assert_eq!(chosen.sample_format, I16);
        let chosen = pick_config(
            &[range(2, I16), range(2, F64), range(2, I32)],
            Some(&default_44(F32)),
        )
        .unwrap();
        assert_eq!(chosen.sample_format, I32);
        // F64 is the last resort when nothing better is offered.
        let chosen = pick_config(
            &[range(2, U8), range(2, F64), range(2, U16)],
            Some(&default_44(F32)),
        )
        .unwrap();
        assert_eq!(chosen.sample_format, F64);
        assert_eq!(chosen.source, SelectionSource::Supported(1));
    }

    #[test]
    fn eight_bit_and_unsigned_formats_are_never_chosen() {
        // Only banned formats are offered → fall back to the default config.
        for banned in [I8, U8, U16, U24, U32, U64] {
            let ranges = [range(2, banned), range(1, banned)];
            let chosen = pick_config(&ranges, Some(&default_44(F32))).unwrap();
            assert_eq!(
                chosen.source,
                SelectionSource::Default,
                "banned format {banned:?} must not be selected"
            );
            assert_eq!(chosen.sample_rate, 44_100);
            assert_eq!(chosen.sample_format, F32);
            // With no default there is no selection at all.
            assert!(pick_config(&ranges, None).is_none());
        }
        // A banned format never beats a lower-ranked allowed format.
        let chosen = pick_config(
            &[range(1, U8), range(2, I16), range(1, I8)],
            Some(&default_44(F32)),
        )
        .unwrap();
        assert_eq!(chosen.sample_format, I16);
        assert_eq!(chosen.source, SelectionSource::Supported(1));
    }

    #[test]
    fn within_same_format_mono_is_preferred_and_list_order_breaks_ties() {
        // F32 stereo first, F32 mono second → mono wins.
        let chosen = pick_config(&[range(2, F32), range(1, F32)], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.source, SelectionSource::Supported(1));
        assert_eq!(chosen.channels, 1);
        // Two mono F32 → first in list order.
        let chosen = pick_config(
            &[range(2, F32), range(1, F32), range(1, F32)],
            Some(&default_44(I16)),
        )
        .unwrap();
        assert_eq!(chosen.source, SelectionSource::Supported(1));
        // Two stereo F32 → first in list order.
        let chosen = pick_config(&[range(2, F32), range(2, F32)], Some(&default_44(I16))).unwrap();
        assert_eq!(chosen.source, SelectionSource::Supported(0));
        // Format priority beats channel count: F32 stereo beats I16 mono.
        let chosen = pick_config(&[range(1, I16), range(2, F32)], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.sample_format, F32);
        assert_eq!(chosen.channels, 2);
        assert_eq!(chosen.source, SelectionSource::Supported(1));
    }

    #[test]
    fn only_ranges_containing_48000_are_candidates() {
        let not_48k = ConfigRange {
            channels: 2,
            min_sample_rate: 44_100,
            max_sample_rate: 44_100,
            sample_format: F32,
        };
        let chosen = pick_config(&[not_48k, range(2, I16)], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.source, SelectionSource::Supported(1));
        assert_eq!(chosen.sample_format, I16);
        assert_eq!(chosen.sample_rate, 48_000);

        // No 48 kHz-capable range at all → default fallback.
        let chosen = pick_config(&[not_48k], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.source, SelectionSource::Default);
        assert_eq!(chosen.sample_rate, 44_100);
    }

    #[test]
    fn supported_48000_range_can_extend_above_48k() {
        let wide = ConfigRange {
            channels: 2,
            min_sample_rate: 48_000,
            max_sample_rate: 96_000,
            sample_format: F32,
        };
        let chosen = pick_config(&[wide], Some(&default_44(F32))).unwrap();
        assert_eq!(chosen.source, SelectionSource::Supported(0));
        assert_eq!(chosen.sample_rate, 48_000);
        assert_eq!(chosen.sample_format, F32);
    }
}
