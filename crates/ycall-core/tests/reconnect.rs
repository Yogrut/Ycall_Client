use std::net::TcpListener;
use std::time::{Duration, Instant};
use ycall_core::{
    Bookmark, Connection, KeyProtection, ReconnectPolicy, bookmark_options, platform,
};

struct PlainProtection;
impl KeyProtection for PlainProtection {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plaintext.to_vec())
    }
    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }
}
static PLAIN: PlainProtection = PlainProtection;

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn reconnect_policy_validates_short_test_thresholds() {
    let policy = ReconnectPolicy {
        initial_delay_ms: 100,
        max_delay_ms: 300,
        total_timeout_ms: 6_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 1_000,
        media_unstable_ms: 200,
        media_timeout_ms: 1_500,
        ..ReconnectPolicy::default()
    };
    policy.validate().unwrap();
}

/// A failed *first* connection must fail fast (old behavior), never enter the
/// 60 s automatic-reconnect loop. Automatic reconnect only starts after a
/// successful Welcome.
#[tokio::test]
async fn initial_connection_failure_is_not_retried() {
    let port = free_tcp_port();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("ycall-core-initial-fail-{nanos}"));
    std::fs::create_dir_all(&directory).unwrap();
    let bookmark = Bookmark {
        address: format!("http://127.0.0.1:{port}"),
        nickname: "alice".into(),
        ..Bookmark::default()
    };
    let options = bookmark_options(&bookmark, platform())
        .unwrap()
        .with_allow_insecure(true);
    let policy = ReconnectPolicy {
        initial_delay_ms: 50,
        max_delay_ms: 100,
        total_timeout_ms: 5_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 300,
        media_unstable_ms: 200,
        media_timeout_ms: 800,
        ..ReconnectPolicy::default()
    };
    let connection = Connection::start_with_policy(directory, options, &PLAIN, policy).unwrap();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(3);
    loop {
        if let Some(status) = connection.status_since(0) {
            assert!(
                status.phase != "reconnecting",
                "initial failure must not enter reconnecting: phase={} message={}",
                status.phase,
                status.message
            );
            if status.phase == "disconnected" {
                let reconnect = status.reconnect.is_some();
                assert!(!reconnect, "reconnect state set on initial failure");
                assert!(
                    status.message.contains("无法连接"),
                    "unexpected initial error: {}",
                    status.message
                );
                assert!(
                    started.elapsed() < Duration::from_secs(4),
                    "initial failure retried instead of failing fast: {:?}",
                    started.elapsed()
                );
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "initial connection failure did not become disconnected"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
