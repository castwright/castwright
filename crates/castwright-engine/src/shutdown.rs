// SPDX-License-Identifier: AGPL-3.0-or-later
//! When the engine stops: Ctrl-C (SIGINT) or, on Unix, SIGTERM — what `kill`, systemd and most
//! supervisors send. Both take the same path, so units stop and clean up after themselves
//! (the program's shared-memory file among them, castwright/castwright#207).

use std::future::Future;
use std::time::Duration;

/// How long open connections (a desk's `/ws`, say) get to finish once a stop is asked for,
/// before units stop anyway.
pub const GRACE: Duration = Duration::from_secs(2);

/// Resolves with the signal's name when the engine should stop. SIGTERM's handler is
/// installed here, at the call, so one that arrives before the future is first polled still
/// counts. Call it from inside the runtime.
pub fn signal() -> std::io::Result<impl Future<Output = &'static str> + Send + 'static> {
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    Ok(async move {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "Ctrl-C"
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sigterm_resolves_the_shutdown_future() {
        let stop = signal().unwrap();
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let got = tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .expect("SIGTERM should end the wait");
        assert_eq!(got, "SIGTERM");
    }
}
