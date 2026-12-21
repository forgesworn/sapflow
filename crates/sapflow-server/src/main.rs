//! sapflow: SRT in, Low-Latency HLS out, with the v4v stream-health callback.

mod accept;
mod callback;
mod config;
#[cfg(test)]
mod epoch_tests;
mod fdlimit;
mod http1;
mod http_lite;
#[cfg(test)]
mod log_capture;
mod media_body;
mod own_http;
mod publish;
mod publish_auth;
mod publish_control;
mod publish_observer;
mod publish_session_store;
mod publish_session_wire;
mod publish_sessions;
mod recorder;
mod recording_outbox;
mod recording_recovery;
#[cfg(test)]
mod recording_recovery_tests;
mod roll_budget;
mod rtmp;
mod shutdown;
mod srt;
mod srt_own;
mod srt_replay;
mod srt_replay_store;
mod stream;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod viewer_tests;
mod whip;
#[cfg(feature = "test-feedback")]
mod whip_feedback;
mod whip_request;
mod whip_tcp;
mod whip_tcp_front;

use std::sync::Arc;

use callback::Callbacks;
use config::{Config, ConfigError};
use stream::Registry;

impl App {
    /// Logs a refused publish, rate-limited.
    pub fn log_refusal(&self, protocol: &str, reason: &dyn std::fmt::Debug) {
        let allowed = self
            .refusal_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow(std::time::Instant::now());
        if let Some(suppressed) = allowed {
            tracing::info!(protocol, ?reason, suppressed, "publish refused");
        }
    }
}

pub struct App {
    pub config: Config,
    pub publish_sessions: Option<publish_sessions::PublishSessions>,
    /// Failed publish attempts per address.
    pub auth_throttle: std::sync::Mutex<sapflow_core::limits::AuthThrottle>,
    /// Refusal log lines, at most 20 a minute.
    pub refusal_log: std::sync::Mutex<sapflow_core::limits::LogLimiter>,
    pub streams: Arc<Registry>,
    pub callbacks: Callbacks,
    pub recording_limits: Arc<recorder::RecordingLimits>,
    /// Key material of SRT callers, kept across SRT listener restarts and,
    /// with `SAPFLOW_SRT_REPLAY_STORE`, across process restarts.
    pub srt_replay: std::sync::Mutex<srt_replay::ReplayGuard>,
}

fn main() -> std::process::ExitCode {
    let config = match Config::load(|k| std::env::var(k).ok(), std::env::args().skip(1)) {
        Ok(c) => c,
        Err(ConfigError::Help) => {
            print!("{}", config::HELP);
            return std::process::ExitCode::SUCCESS;
        }
        Err(ConfigError::Version) => {
            println!("sapflow {}", env!("CARGO_PKG_VERSION"));
            return std::process::ExitCode::SUCCESS;
        }
        Err(ConfigError::Invalid(msg)) => {
            eprintln!("sapflow: {msg}\nRun sapflow --help for the settings.");
            return std::process::ExitCode::from(2);
        }
    };

    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::new(log_directives(
            std::env::var("RUST_LOG").ok().as_deref(),
        )))
        .init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("sapflow: cannot start runtime: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(config));
    // Dropping the runtime would wait without bound for blocking file work
    // that a stalled recording left behind.
    runtime.shutdown_timeout(shutdown::RUNTIME);
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "sapflow stopped");
            std::process::ExitCode::FAILURE
        }
    }
}

/// The lowest cgroup memory limit over this process's cgroup and its
/// parents, on Linux. None elsewhere or when unlimited.
fn memory_limit() -> Option<u64> {
    memory_limit_with(
        || std::fs::read_to_string("/proc/self/cgroup").ok(),
        |file| std::fs::read_to_string(format!("/sys/fs/cgroup{file}")).ok(),
    )
}

fn memory_limit_with(
    read_proc_cgroup: impl FnOnce() -> Option<String>,
    mut read_cgroup_file: impl FnMut(&str) -> Option<String>,
) -> Option<u64> {
    let own = read_proc_cgroup()?;
    sapflow_core::memory::limit_files(&own)
        .iter()
        .filter_map(|file| read_cgroup_file(file))
        .filter_map(|contents| sapflow_core::memory::parse_limit(&contents))
        .min()
}

fn log_memory_limits(config: &Config) {
    let budgets = config.memory_budgets;
    let combined_bytes = budgets.total_bytes();
    tracing::info!(
        presentations = config.max_presentations,
        fragment_bytes = budgets.fragment_bytes,
        fragment_source = %budgets.fragment_source,
        retained_bytes = budgets.retained_bytes,
        retained_source = %budgets.retained_source,
        combined_bytes,
        memory_limit = budgets.memory_limit,
        safe_max_bytes = budgets.safe_max_bytes,
        response_deadline_secs = config.http_body_timeout.as_secs(),
        "retained HLS limits"
    );
    if let (Some(limit), Some(safe_max)) = (budgets.memory_limit, budgets.safe_max_bytes)
        && budgets.was_reduced()
        && !budgets.exceeds_safe_share()
    {
        tracing::info!(
            fragment_bytes = budgets.fragment_bytes,
            fragment_source = %budgets.fragment_source,
            retained_bytes = budgets.retained_bytes,
            retained_source = %budgets.retained_source,
            combined_bytes,
            memory_limit = limit,
            safe_max_bytes = safe_max,
            "reduced default HLS memory budgets to fit three quarters of the cgroup memory limit"
        );
    }
    // The fragment budget and the retention pool beside it together bound
    // fragment memory.
    if let (Some(limit), Some(suggested_max)) = (budgets.memory_limit, budgets.safe_max_bytes)
        && budgets.exceeds_safe_share()
    {
        tracing::warn!(
            fragment_bytes = budgets.fragment_bytes,
            fragment_source = %budgets.fragment_source,
            retained_bytes = budgets.retained_bytes,
            retained_source = %budgets.retained_source,
            combined_bytes,
            memory_limit = limit,
            suggested_max,
            "SAPFLOW_MAX_FRAGMENT_BYTES plus SAPFLOW_MAX_RETAINED_BYTES is above three quarters of the memory limit: a high-bitrate publisher can get the server killed instead of refused; lower them, so that together they are at most suggested_max, or raise the limit"
        );
    }
}

async fn run(config: Config) -> std::io::Result<()> {
    let config = config.with_memory_limit(memory_limit());
    let (before, after) = fdlimit::raise();
    if after < 4_096 {
        tracing::warn!(
            before,
            after,
            "open-file limit is low; viewers past it will be refused"
        );
    } else {
        tracing::info!(before, after, "open-file limit");
    }
    if config.publish_auth.is_some() {
        tracing::info!("publishers are authorised by the app (SAPFLOW_PUBLISH_AUTH_URL)");
    } else if config.publisher.is_none() && config.control.is_none() {
        tracing::warn!("SAPFLOW_OPEN_PUBLISH=1: anyone can publish to any stage path");
    }
    if config.callback_url.is_none() {
        tracing::warn!("no SAPFLOW_CALLBACK_URL: stream events are only logged");
    }
    let publish_sessions = match &config.control {
        Some(control) => Some(
            publish_sessions::PublishSessions::open(control, config.callback_url.is_some())
                .await
                .map_err(|_| {
                    std::io::Error::other("cannot open scoped publish-session authority")
                })?,
        ),
        None => None,
    };
    let srt_replay = match &config.srt_replay_store {
        Some(path) => {
            let (store, records) = srt_replay_store::ReplayStore::open(path).map_err(|e| {
                std::io::Error::other(format!("SAPFLOW_SRT_REPLAY_STORE {}: {e}", path.display()))
            })?;
            if store.created() {
                let mode = if config.control.is_some() {
                    "scoped publish sessions"
                } else {
                    "SRT app keys"
                };
                tracing::warn!(
                    mode,
                    "SRT replay store created empty: right on a first start; if this mode was in use before, the replay store is not on a persistent volume and every restart forgets admitted key material"
                );
            } else {
                tracing::info!(admitted = records.len(), "SRT replay store read");
            }
            srt_replay::ReplayGuard::with_store(store, records)
        }
        None => srt_replay::ReplayGuard::default(),
    };
    // Recordings owe callbacks only when there is a URL to send them to.
    let outbox = match (&config.recordings, &config.callback_url) {
        (Some(dir), Some(_)) => open_outbox(dir.clone()).await,
        _ => None,
    };
    // Listed before any listener starts: none of this run's own entries.
    let recovery = match &outbox {
        Some(outbox) => {
            let outbox = outbox.clone();
            tokio::task::spawn_blocking(move || {
                recording_recovery::Pending::list(&outbox, recording_recovery::MAX_PER_START)
            })
            .await
            .ok()
        }
        None => None,
    };
    let mut callbacks =
        Callbacks::start(config.callback_url.clone(), config.callback_secret.clone());
    if let Some(outbox) = &outbox {
        callbacks = callbacks.with_outbox(outbox.clone());
    }
    let app = Arc::new(App {
        srt_replay: std::sync::Mutex::new(srt_replay),
        recording_limits: Arc::new(recorder::RecordingLimits::new(config.max_publishers)),
        publish_sessions,
        callbacks,
        streams: Arc::new(
            Registry::with_budgets(
                config.max_presentations,
                config.max_fragment_bytes,
                config.max_retained_bytes,
            )
            .with_ts_concert_audio(config.ts_concert_audio)
            .with_takeover_silence(config.takeover_silence),
        ),
        refusal_log: std::sync::Mutex::new(sapflow_core::limits::LogLimiter::new(
            20,
            std::time::Duration::from_secs(60),
        )),
        auth_throttle: std::sync::Mutex::new(sapflow_core::limits::AuthThrottle::new(
            10,
            std::time::Duration::from_secs(60),
        )),
        config,
    });

    log_memory_limits(&app.config);

    // Viewers are served on our own event loop, not on tokio.
    let threads = app.config.http_threads;
    let listener = std::net::TcpListener::bind(app.config.http_addr)?;
    own_http::spawn(
        app.clone(),
        listener,
        threads,
        own_http::Timeouts {
            body: app.config.http_body_timeout,
            ..own_http::Timeouts::default()
        },
    )?;
    tracing::info!(addr = %app.config.http_addr, threads, "HLS listening (own event loop)");
    // WHIP's sockets are bound here, before anything is served, so a bad
    // address stops the server; with WHIP off nothing is bound.
    let whip_sockets = match &app.config.whip {
        Some(config) => Some(whip::Sockets::bind(config).await?),
        None => None,
    };
    let whip_task = tokio::spawn({
        let app = app.clone();
        async move {
            match whip_sockets {
                Some(sockets) => whip::serve(app, sockets).await,
                None => std::future::pending().await,
            }
        }
    });
    let srt_task = tokio::spawn(srt::listen(app.clone(), app.config.srt_addr));
    // Unfinished RTMP connections, counted across both listeners.
    let rtmp_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rtmp_task = tokio::spawn({
        let app = app.clone();
        let active = rtmp_active.clone();
        async move {
            match app.config.rtmp_addr {
                Some(addr) => rtmp::listen(app.clone(), addr, rtmp::Front::Direct, active).await,
                None => std::future::pending().await,
            }
        }
    });
    let rtmp_proxy_task = tokio::spawn({
        let app = app.clone();
        async move {
            match app.config.rtmp_proxy {
                Some(proxy) => {
                    let front = rtmp::Front::Proxied(proxy.trusted);
                    rtmp::listen(app.clone(), proxy.addr, front, rtmp_active).await
                }
                None => std::future::pending().await,
            }
        }
    });
    let control_task = tokio::spawn({
        let app = app.clone();
        async move {
            if let Some(control) = &app.config.control {
                let listener = tokio::net::TcpListener::bind(control.addr).await?;
                tracing::info!(addr=%control.addr,"private scoped control listening");
                publish_control::serve(listener, app).await
            } else {
                std::future::pending().await
            }
        }
    });
    let expiry_task = tokio::spawn({
        let app = app.clone();
        async move {
            let Some(sessions) = &app.publish_sessions else {
                return std::future::pending::<std::io::Result<()>>().await;
            };
            sessions
                .run_expiry()
                .await
                .map_err(|_| std::io::Error::other("scoped authority failed closed"))
        }
    });
    if let Some(dir) = &app.config.recordings {
        tracing::info!(dir = %dir.display(), "recording shows");
        tokio::spawn(recorder::expire_forever(
            dir.clone(),
            app.config.record_delete_after,
            outbox.clone(),
        ));
    }
    // Publishers connect while earlier runs' recordings are reported.
    let recovery_task = tokio::spawn({
        let app = app.clone();
        async move {
            if let (Some(outbox), Some(pending)) = (outbox, recovery)
                && pending.len() > 0
            {
                recording_recovery::run(
                    outbox,
                    pending,
                    app.callbacks.clone(),
                    app.config.record_delete_after,
                    recording_recovery::Pacing::PRODUCTION,
                )
                .await;
            }
        }
    });

    // Stopped once every stream has ended, so that no claim can come between.
    let listeners = [
        srt_task.abort_handle(),
        rtmp_task.abort_handle(),
        rtmp_proxy_task.abort_handle(),
        control_task.abort_handle(),
        whip_task.abort_handle(),
        expiry_task.abort_handle(),
        // A stop sends no more recovered recordings, and does not wait for
        // the one in flight on its own lane: what it has not delivered
        // stays owed for the next start.
        recovery_task.abort_handle(),
    ];
    tokio::select! {
        () = stop_signal() => {
            // A second signal, as a second ctrl-c, exits without waiting.
            tokio::select! {
                _ = shutdown::stop(&app, &listeners, shutdown::DEADLINE) => {}
                () = stop_signal() => {
                    tracing::warn!("second stop signal; exiting without waiting for recordings or callbacks");
                }
            }
            Ok(())
        }
        r = srt_task => match r {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e)),
        },
        r = rtmp_task => match r {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e)),
        },
        r = rtmp_proxy_task => match r {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e)),
        },
        r = control_task => r.map_err(std::io::Error::other)?,
        r = whip_task => r.map_err(std::io::Error::other)?,
        r = expiry_task => r.map_err(std::io::Error::other)?,
    }
}

/// The recording outbox in `dir`, or None, loudly: recording goes on
/// without it, but a recording a crash interrupts then goes unreported.
async fn open_outbox(dir: std::path::PathBuf) -> Option<Arc<recording_outbox::Outbox>> {
    let opened = tokio::task::spawn_blocking(move || recording_outbox::Outbox::open(&dir)).await;
    match opened {
        Ok(Ok(outbox)) => Some(Arc::new(outbox)),
        Ok(Err(error)) => {
            tracing::error!(
                %error,
                "recording outbox unavailable: recordings are made and reported as before, but one that a crash, SIGKILL or power cut interrupts, or whose callback is not delivered, will not be reported at the next start"
            );
            None
        }
        Err(_) => None,
    }
}

/// The log filter: `RUST_LOG` if set, else `info`. h264-reader logs an error
/// for every byte of a damaged or mid-frame Annex B stream and then carries
/// on; a publisher that starts mid-frame produced thousands of lines a
/// second. That source is off unless `RUST_LOG` names it.
fn log_directives(rust_log: Option<&str>) -> String {
    let base = match rust_log.map(str::trim) {
        Some(v) if !v.is_empty() => v,
        _ => "info",
    };
    if base.contains("h264_reader") {
        base.to_string()
    } else {
        format!("{base},h264_reader::annexb=off")
    }
}

/// Ctrl-C, or SIGTERM from `docker stop` and systemd. As a container's first
/// process, an unhandled SIGTERM is ignored and the stop waits for a kill.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod log_tests {
    use super::log_directives;

    #[test]
    fn h264_reader_noise_is_off_by_default() {
        assert_eq!(log_directives(None), "info,h264_reader::annexb=off");
        assert_eq!(log_directives(Some("  ")), "info,h264_reader::annexb=off");
        assert_eq!(log_directives(Some("warn")), "warn,h264_reader::annexb=off");
    }

    #[test]
    fn naming_h264_reader_in_rust_log_keeps_it() {
        assert_eq!(
            log_directives(Some("debug,h264_reader=error")),
            "debug,h264_reader=error"
        );
    }
}

#[cfg(test)]
mod memory_tests {
    use super::{log_memory_limits, memory_limit_with};
    use crate::config::Config;
    use crate::log_capture::Capture;

    const MIB: u64 = 1024 * 1024;

    fn load_config(env: &[(&str, &str)], limit: Option<u64>) -> Config {
        let mut pairs = vec![("SAPFLOW_OPEN_PUBLISH", "1")];
        pairs.extend_from_slice(env);
        Config::load(
            |key| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).to_owned())
            },
            std::iter::empty(),
        )
        .expect("valid test config")
        .with_memory_limit(limit)
    }

    fn capture_logs(config: &Config) -> String {
        let capture = Capture::start();
        log_memory_limits(config);
        capture.text()
    }

    #[test]
    fn cgroup_reader_picks_lowest_finite_limit_and_sizes_default_config() {
        let limit = memory_limit_with(
            || Some("0::/system.slice/sapflow.service\n".into()),
            |file| match file {
                "/system.slice/sapflow.service/memory.max" => Some("max\n".into()),
                "/system.slice/memory.max" => Some("536870912\n".into()),
                "/memory.max" => Some("402653184\n".into()),
                _ => None,
            },
        );
        assert_eq!(limit, Some(384 * MIB));

        let config = load_config(&[], limit);
        assert_eq!(config.max_fragment_bytes, 241_591_911);
        assert_eq!(config.max_retained_bytes, 60_397_977);
        assert_eq!(config.memory_budgets.total_bytes(), 288 * MIB);

        let unlimited = memory_limit_with(|| Some("0::/\n".into()), |_| Some("max\n".into()));
        assert_eq!(unlimited, None);
        assert_eq!(
            memory_limit_with(|| None, |_| Some("402653184".into())),
            None
        );
    }

    #[test]
    fn startup_logs_expose_resolved_budgets_and_warn_only_when_unsafe() {
        // No cgroup limit: standard defaults, no reduction line, no warning.
        let logs = capture_logs(&load_config(&[], None));
        assert!(logs.contains("retained HLS limits"), "{logs}");
        assert!(logs.contains("fragment_bytes=536870912"), "{logs}");
        assert!(logs.contains("fragment_source=default"), "{logs}");
        assert!(logs.contains("retained_bytes=134217728"), "{logs}");
        assert!(logs.contains("retained_source=default"), "{logs}");
        assert!(logs.contains("combined_bytes=671088640"), "{logs}");
        assert!(!logs.contains("memory_limit="), "{logs}");
        assert!(!logs.contains("safe_max_bytes="), "{logs}");
        assert!(
            !logs.contains("reduced default HLS memory budgets"),
            "{logs}"
        );
        assert!(!logs.contains("WARN"), "{logs}");

        // Large cgroup limit: standard defaults already fit, no reduction or warning.
        let logs = capture_logs(&load_config(&[], Some(1024 * MIB)));
        assert!(logs.contains("fragment_bytes=536870912"), "{logs}");
        assert!(logs.contains("fragment_source=default"), "{logs}");
        assert!(logs.contains("retained_bytes=134217728"), "{logs}");
        assert!(logs.contains("retained_source=default"), "{logs}");
        assert!(logs.contains("memory_limit=1073741824"), "{logs}");
        assert!(logs.contains("safe_max_bytes=805306368"), "{logs}");
        assert!(
            !logs.contains("reduced default HLS memory budgets"),
            "{logs}"
        );
        assert!(!logs.contains("WARN"), "{logs}");

        // Tight 384 MiB cgroup limit: defaults reduced to fit 288 MiB, no warning.
        let logs = capture_logs(&load_config(&[], Some(384 * MIB)));
        assert!(logs.contains("fragment_bytes=241591911"), "{logs}");
        assert!(logs.contains("fragment_source=cgroup-reduced"), "{logs}");
        assert!(logs.contains("retained_bytes=60397977"), "{logs}");
        assert!(logs.contains("retained_source=cgroup-reduced"), "{logs}");
        assert!(logs.contains("combined_bytes=301989888"), "{logs}");
        assert!(logs.contains("memory_limit=402653184"), "{logs}");
        assert!(logs.contains("safe_max_bytes=301989888"), "{logs}");
        assert!(
            logs.contains(
                "reduced default HLS memory budgets to fit three quarters of the cgroup memory limit"
            ),
            "{logs}"
        );
        assert!(!logs.contains("WARN"), "{logs}");

        // Explicit 256 MiB live on 384 MiB cgroup: honoured, retention trimmed to 32 MiB, safe.
        let logs = capture_logs(&load_config(
            &[("SAPFLOW_MAX_FRAGMENT_BYTES", "268435456")],
            Some(384 * MIB),
        ));
        assert!(logs.contains("fragment_bytes=268435456"), "{logs}");
        assert!(logs.contains("fragment_source=explicit"), "{logs}");
        assert!(logs.contains("retained_bytes=33554432"), "{logs}");
        assert!(logs.contains("retained_source=cgroup-reduced"), "{logs}");
        assert!(logs.contains("combined_bytes=301989888"), "{logs}");
        assert!(
            logs.contains(
                "reduced default HLS memory budgets to fit three quarters of the cgroup memory limit"
            ),
            "{logs}"
        );
        assert!(!logs.contains("WARN"), "{logs}");

        // Explicit 300 MiB live alone exceeds 288 MiB share: honoured, retention at 1 B, warns.
        let logs = capture_logs(&load_config(
            &[("SAPFLOW_MAX_FRAGMENT_BYTES", "314572800")],
            Some(384 * MIB),
        ));
        assert!(logs.contains("fragment_bytes=314572800"), "{logs}");
        assert!(logs.contains("fragment_source=explicit"), "{logs}");
        assert!(logs.contains("retained_bytes=1"), "{logs}");
        assert!(logs.contains("retained_source=cgroup-reduced"), "{logs}");
        assert!(logs.contains("combined_bytes=314572801"), "{logs}");
        assert!(
            !logs.contains("reduced default HLS memory budgets to fit"),
            "{logs}"
        );
        assert!(logs.contains("WARN"), "{logs}");
        assert!(
            logs.contains("is above three quarters of the memory limit"),
            "{logs}"
        );
        assert!(logs.contains("suggested_max=301989888"), "{logs}");

        // Both explicit and unsafe: honoured unchanged, warns with suggested_max.
        let logs = capture_logs(&load_config(
            &[
                ("SAPFLOW_MAX_FRAGMENT_BYTES", "268435456"),
                ("SAPFLOW_MAX_RETAINED_BYTES", "134217728"),
            ],
            Some(384 * MIB),
        ));
        assert!(logs.contains("fragment_bytes=268435456"), "{logs}");
        assert!(logs.contains("fragment_source=explicit"), "{logs}");
        assert!(logs.contains("retained_bytes=134217728"), "{logs}");
        assert!(logs.contains("retained_source=explicit"), "{logs}");
        assert!(logs.contains("combined_bytes=402653184"), "{logs}");
        assert!(
            !logs.contains("reduced default HLS memory budgets to fit"),
            "{logs}"
        );
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("suggested_max=301989888"), "{logs}");
    }
}
