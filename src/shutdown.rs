//! Ends the runner's current command when the operator stops the runner.

use std::future::{self, Future};

/// Drops the command when the runner is asked to stop, so that its guards kill
/// child process groups and remove scratch directories.
pub async fn until_interrupted<T>(
    command: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    #[cfg(unix)]
    let terminated = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => signal.recv().await,
            Err(_) => future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminated = future::pending::<Option<()>>();
    tokio::select! {
        result = command => result,
        Ok(()) = tokio::signal::ctrl_c() => Err("interrupted".into()),
        _ = terminated => Err("terminated".into()),
    }
}
