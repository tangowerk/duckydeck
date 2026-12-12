//! Label font: a fontconfig family (`font` in `config.toml`, default
//! `sans-serif`), resolved to a file so the renderer loads just that one face.

use crate::command::{CommandRunner, CommandSpec};

const DEFAULT_FAMILY: &str = "sans-serif";

/// Font file bytes of `family` (`None` = the default), `None` if anything fails.
pub async fn load(runner: &dyn CommandRunner, family: Option<&str>) -> Option<Vec<u8>> {
    let family = family
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or(DEFAULT_FAMILY);
    let file = run(
        runner,
        CommandSpec::new("fc-match").args(["-f", "%{file}", family]),
    )
    .await?;
    match std::fs::read(&file) {
        Ok(data) => Some(data),
        Err(e) => {
            tracing::warn!(file, error = %e, "reading the label font failed");
            None
        }
    }
}

async fn run(runner: &dyn CommandRunner, spec: CommandSpec) -> Option<String> {
    match runner.run(&spec).await {
        Ok(out) if out.success() => {
            let s = out.stdout.trim().to_owned();
            (!s.is_empty()).then_some(s)
        }
        Ok(out) => {
            tracing::warn!(
                program = spec.program,
                stderr = out.stderr.trim(),
                "font lookup failed"
            );
            None
        }
        Err(e) => {
            tracing::warn!(program = spec.program, error = %e, "font lookup failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, RecordingRunner};

    #[tokio::test]
    async fn resolves_family_to_file() {
        let runner = RecordingRunner::with_response(CommandOutput {
            status: Some(0),
            stdout: "/nonexistent/Font.ttf\n".into(),
            stderr: String::new(),
        });
        assert!(load(&runner, Some("Inter")).await.is_none());
        assert!(load(&runner, Some(" ")).await.is_none());
        assert!(load(&runner, None).await.is_none());
        assert_eq!(
            runner.command_lines(),
            [
                "fc-match -f %{file} Inter",
                "fc-match -f %{file} sans-serif",
                "fc-match -f %{file} sans-serif"
            ]
        );
    }

    #[tokio::test]
    async fn stops_on_failure() {
        let runner = RecordingRunner::with_response(CommandOutput {
            status: Some(1),
            ..CommandOutput::default()
        });
        assert!(load(&runner, None).await.is_none());
        assert_eq!(runner.command_lines().len(), 1);
    }
}
