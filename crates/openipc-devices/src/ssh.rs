use async_trait::async_trait;
use openipc_core::ssh::{CommandResult, LsParser, RemoteEntry, RemotePathGuard, SshEndpoint};
use openipc_core::traits::SshClient;
use openipc_core::{CoreError, CoreResult};
use tokio::process::Command;

/// Executes SSH commands on OpenIPC cameras using the host's OpenSSH client binary (`ssh`).
/// Works seamlessly across Windows 10/11, Linux, and macOS without native libssh2 C build deps.
#[derive(Debug, Clone, Default)]
pub struct SystemSshClient;

impl SystemSshClient {
    pub fn new() -> Self {
        Self
    }

    pub async fn list_dir(
        &self,
        endpoint: &SshEndpoint,
        remote_dir: &str,
    ) -> CoreResult<Vec<RemoteEntry>> {
        let escaped = shell_quote(remote_dir);
        let res = self.execute(endpoint, &format!("ls -la {escaped}")).await?;
        if res.exit_code != 0 {
            return Err(CoreError::Protocol(format!(
                "remote ls failed (exit {}): {}",
                res.exit_code, res.stderr
            )));
        }
        Ok(LsParser::parse(&res.stdout))
    }

    pub async fn remove_file(&self, endpoint: &SshEndpoint, remote_path: &str) -> CoreResult<()> {
        if RemotePathGuard::is_protected(remote_path) {
            return Err(CoreError::InvalidArgument(format!(
                "refusing to delete protected top-level path '{remote_path}'"
            )));
        }
        let res = self
            .execute(endpoint, &format!("rm -f {}", shell_quote(remote_path)))
            .await?;
        if res.exit_code != 0 {
            return Err(CoreError::Protocol(format!(
                "remote delete failed: {}",
                res.stderr
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl SshClient for SystemSshClient {
    async fn execute(&self, endpoint: &SshEndpoint, command: &str) -> CoreResult<CommandResult> {
        let port = endpoint.port.to_string();
        let target = format!("{}@{}", endpoint.credentials.username, endpoint.host);
        let output = Command::new("ssh")
            .args([
                "-p",
                &port,
                "-o",
                "ConnectTimeout=8",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=accept-new",
                &target,
                command,
            ])
            .output()
            .await
            .map_err(|e| CoreError::Io(format!("failed to launch ssh: {e}")))?;

        Ok(CommandResult {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    }
}

fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}
