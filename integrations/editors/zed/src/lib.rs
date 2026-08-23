use zed_extension_api::{self as zed, LanguageServerId, Result};

struct MarksheetExtension;

impl zed::Extension for MarksheetExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let command = worktree.which("marksheet").ok_or_else(|| {
            "install the Marksheet CLI on PATH before enabling the Marksheet language server"
                .to_owned()
        })?;
        Ok(zed::Command {
            command,
            args: vec!["lsp".to_owned()],
            env: Vec::new(),
        })
    }
}

zed::register_extension!(MarksheetExtension);
