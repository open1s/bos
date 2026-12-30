//! The BSH extension platform.

#![allow(dead_code)]

pub(crate) mod activation;
mod agent;
pub(crate) mod agent_surface;
pub(crate) mod capability_provider;
use std::sync::Arc;

mod cli;
pub(crate) mod commands;
#[cfg(test)]
mod e2e;
mod errors;
mod framework;
pub(crate) mod hooks;
pub(crate) mod host;
pub(crate) mod live;
pub(crate) mod memory;
pub(crate) mod notes;
pub(crate) mod publication;
pub(crate) mod runs;
pub(crate) mod surface;
pub(crate) mod tasks;
pub(crate) mod terminal;
pub(crate) use host::shutdown;

/// The process-wide event dispatcher for extension tool seams.
static DISPATCHER: std::sync::OnceLock<Arc<ferris_sdk::composable::dispatch::EventDispatcher>> =
    std::sync::OnceLock::new();

pub(crate) fn dispatcher() -> Arc<ferris_sdk::composable::dispatch::EventDispatcher> {
    Arc::clone(
        DISPATCHER
            .get_or_init(|| Arc::new(ferris_sdk::composable::dispatch::EventDispatcher::new())),
    )
}

/// A process-wide Tokio runtime for extension work that starts outside a Tokio
/// context, such as a GPUI click listener. Extension runtimes own Tokio process
/// pipes and WASM async bindings, so spawning them from GPUI's executor alone
/// panics with "there is no reactor running".
fn extension_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("bsh-extension-runtime")
            .build()
            .expect("extension Tokio runtime")
    })
}

pub(crate) async fn run_on_tokio<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    extension_runtime().spawn(async move {
        let _ = tx.send(future.await);
    });
    rx.await.expect("extension runtime task")
}

/// Block a synchronous host callback on the extension runtime.
pub(crate) fn block_on_tokio_scoped<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(|| extension_runtime().block_on(future))
            .join()
            .expect("extension activation thread")
    })
}

/// Spawn a future on the shared extension Tokio runtime without blocking GPUI.
pub(crate) fn spawn_async<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    extension_runtime().spawn(future)
}

pub(crate) fn block_on_tokio<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || extension_runtime().block_on(future))
            .join()
            .expect("extension activation thread")
    } else {
        extension_runtime().block_on(future)
    }
}

/// The managed extension root for a settings document.
pub(crate) fn store_root(settings: &crate::settings::Settings) -> std::path::PathBuf {
    host::extension_root(settings)
}
pub(crate) mod market;
pub(crate) mod vscode_market;

pub(crate) use ferris_sdk::events::topics;
pub(crate) use host::{
    CommandSurface, activate, approve_process, cached_commands, grant_required,
    install_with_fibers, launch_surfaces, live_panel, panel_epoch, panels, publish, statuses,
    take_editor_diffs, take_editor_opens, take_quick_inputs, themes, uninstall,
};
#[cfg(test)]
pub(crate) use host::{push_editor_open, push_quick_input};

/// Run the developer CLI and return the process exit code.
pub(crate) fn cli(args: &[String]) -> i32 {
    cli::run(args)
}

#[cfg(test)]
mod bridge_tests {
    use super::run_on_tokio;

    #[tokio::test]
    async fn extension_work_runs_on_the_extension_runtime() {
        let output = run_on_tokio(async {
            tokio::process::Command::new("python3")
                .args(["-c", "print('bridge')"])
                .output()
                .await
        })
        .await
        .expect("process");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "bridge");
    }
}
