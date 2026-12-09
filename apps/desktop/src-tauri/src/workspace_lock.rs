use conxol_vault::workspace_lock::{ConfigureLock, LockStatus};
pub use conxol_vault::workspace_lock::{NativeVault, WorkspaceLock};
use std::time::Duration;
use tauri::{Emitter, Manager, State};
use zeroize::Zeroizing;

pub(super) fn allows_command(locked: bool, command: &str) -> bool {
    !locked
        || matches!(
            command,
            "workspace_lock_status"
                | "terminal_window_return"
                | "workspace_unlock"
                | "workspace_lock_now"
                | "workspace_activity"
                | "workspace_backup_restart"
        )
}

#[tauri::command]
pub fn workspace_lock_status(state: State<'_, WorkspaceLock>) -> Result<LockStatus, String> {
    state.status()
}
#[tauri::command]
pub fn workspace_activity(state: State<'_, WorkspaceLock>) {
    state.activity();
}
#[tauri::command]
pub fn workspace_lock_now(
    app: tauri::AppHandle,
    state: State<'_, WorkspaceLock>,
) -> Result<LockStatus, String> {
    if state.lock_now() {
        app.state::<crate::firewall::FirewallConnection>()
            .clear_elevation();
        let _ = app.emit("workspace://locked", ());
    }
    state.status()
}
#[tauri::command]
pub async fn workspace_unlock(
    state: State<'_, WorkspaceLock>,
    pin: Zeroizing<String>,
) -> Result<LockStatus, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.unlock(&pin))
        .await
        .map_err(|_| "PIN verification failed.".to_owned())?
}
#[tauri::command]
pub async fn workspace_lock_configure(
    state: State<'_, WorkspaceLock>,
    request: ConfigureLock,
) -> Result<LockStatus, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.configure(request))
        .await
        .map_err(|_| "Could not update workspace lock.".to_owned())?
}
pub fn start_idle_monitor(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if app.state::<WorkspaceLock>().lock_if_idle() {
                app.state::<crate::firewall::FirewallConnection>()
                    .clear_elevation();
                let _ = app.emit("workspace://locked", ());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::allows_command;

    #[test]
    fn locked_workspace_restricts_tauri_commands() {
        for command in [
            "session_list",
            "vault_put",
            "clipboard_read_text",
            "clipboard_write_text",
            "ssh_write",
            "terminal_spawn",
            "workspace_lock_configure",
        ] {
            assert!(!allows_command(true, command));
        }
        assert!(allows_command(true, "workspace_unlock"));
        assert!(allows_command(true, "workspace_lock_status"));
        assert!(allows_command(false, "session_list"));
    }
}
