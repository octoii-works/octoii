//! Invoke bounded host tools as the current Proc.
mod stdio;

use clap::Args;
use octoii_protocol::syscall::{Syscall, SyscallReply};

#[derive(Args)]
pub(crate) struct Exec {
    #[arg(
        required_unless_present = "proc_mcp",
        conflicts_with = "proc_mcp",
        value_name = "JS"
    )]
    code: Option<String>,
    #[arg(long, hide = true)]
    proc_mcp: bool,
}

impl Exec {
    pub(crate) async fn run(self) -> crate::Result<()> {
        let client = crate::commands::managed_only_client()?;
        if self.proc_mcp {
            return stdio::serve(client).await;
        }
        let code = self.code.expect("Clap requires script source");
        match client.call_syscall(Syscall::ExecuteProc { code }).await? {
            SyscallReply::ToolValue { json } => {
                println!("{json}");
                Ok(())
            }
            _ => Err(std::io::Error::other("invalid Proc tool response").into()),
        }
    }
}
