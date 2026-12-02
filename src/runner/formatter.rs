use std::{env, fs, time::Duration};

use anyhow::{Context as _, Result, anyhow, ensure};
use tempfile::TempDir;
use tokio::process::Command;

use super::{ProcessOutput, find_executable, local_command, run_process, runtime_directories};

const FORMAT_TIMEOUT: Duration = Duration::from_secs(5);
const FORMAT_OUTPUT_BYTES: usize = 1024 * 1024;
const INDENT: &str = "    ";
const WRAPPER_OPEN: &str = "fn __aoc_format_snippet() {";
const WRAPPER_CLOSE: &str = "}\n";

/// Formats a Rust solution snippet with local rustfmt without modifying its file.
///
/// # Errors
/// Returns an error if rustfmt is unavailable, rejects the snippet, or cannot complete formatting.
pub(crate) async fn format_rust(source: String) -> Result<String> {
    let (header, body) = split_header(&source);
    if body.is_empty() {
        return Ok(source);
    }

    let (_dir, command) = tokio::task::spawn_blocking(formatter_command)
        .await
        .context("Could not prepare Rust formatting")??;
    let wrapped = wrap(header, body);
    let ProcessOutput {
        status,
        stdout,
        stderr,
    } = run_process(
        command,
        "rustfmt",
        Some(&wrapped),
        FORMAT_TIMEOUT,
        FORMAT_OUTPUT_BYTES,
    )
    .await;
    let status = status?;
    if !status.success() {
        let mut message =
            format!("Could not format the Rust solution: rustfmt exited with {status}.");
        stderr.append_to(&mut message, "stderr");
        return Err(anyhow!(message));
    }
    ensure!(
        !stdout.truncated,
        "Formatted Rust exceeds the {FORMAT_OUTPUT_BYTES}-byte size limit."
    );
    let formatted = String::from_utf8(stdout.bytes).context("rustfmt returned non-UTF-8 text")?;
    unwrap(header, &formatted)
}

fn formatter_command() -> Result<(TempDir, Command)> {
    let directories = runtime_directories();
    let executable = find_executable("rustfmt", &directories).context(
        "Could not find rustfmt. Install it with `rustup component add rustfmt` or add it to PATH.",
    )?;
    let search_path = env::join_paths(directories).context("Could not set the runtime PATH")?;
    let dir = tempfile::tempdir().context("Could not create a temporary formatter directory")?;
    let working_dir = dir
        .path()
        .canonicalize()
        .context("Could not open the temporary formatter directory")?;
    // Point to a specific config file so neither the project nor HOME controls formatting.
    let config = working_dir.join("rustfmt.toml");
    fs::write(
        &config,
        "hard_tabs = false\ntab_spaces = 4\nnewline_style = \"Unix\"\nstyle_edition = \"2024\"\n",
    )
    .context("Could not write temporary rustfmt settings")?;
    let mut command = local_command(&executable, &working_dir, &search_path);
    command
        .args([
            "--edition=2024",
            "--emit=stdout",
            "--color=never",
            "--config-path",
        ])
        .arg(config);
    Ok((dir, command))
}

fn split_header(source: &str) -> (&str, &str) {
    // Keep the entire leading comment header, including any `// crate:` directives, verbatim.
    let header_len = source
        .split_inclusive('\n')
        .take_while(|line| {
            let line = line.trim_start();
            line.is_empty() || line.starts_with("//")
        })
        .map(str::len)
        .sum();
    source.split_at(header_len)
}

fn wrap(header: &str, body: &str) -> String {
    let mut wrapped = String::with_capacity(body.len() + header.len() + WRAPPER_OPEN.len() + 2);
    wrapped.push_str(WRAPPER_OPEN);
    wrapped.push('\n');
    // Keep rustfmt's diagnostic line numbers aligned with the editor, plus the wrapper line.
    wrapped.extend(header.lines().map(|_| '\n'));
    // Uniform indentation is reversible, including on lines inside multiline string literals.
    for line in body.split_inclusive('\n') {
        wrapped.push_str(INDENT);
        wrapped.push_str(line);
    }
    if !wrapped.ends_with('\n') {
        wrapped.push('\n');
    }
    wrapped.push_str(WRAPPER_CLOSE);
    wrapped
}

fn unwrap(header: &str, formatted: &str) -> Result<String> {
    let body = formatted
        .strip_prefix(WRAPPER_OPEN)
        .and_then(|body| body.strip_suffix(WRAPPER_CLOSE))
        .context("rustfmt did not return the expected Rust snippet")?;
    let mut source = String::with_capacity(header.len() + body.len());
    source.push_str(header);
    if let Some(body) = body.strip_prefix('\n') {
        for line in body.split_inclusive('\n') {
            source.push_str(line.strip_prefix(INDENT).unwrap_or(line));
        }
    } else if !body.is_empty() {
        source.push_str(body.trim());
        source.push('\n');
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_snippet_preserves_literal_whitespace_and_header() {
        let header = "  // crate: itertools=0.14  \n\n";
        let formatted = concat!(
            "fn __aoc_format_snippet() {\n",
            "    use itertools::Itertools;\n",
            "    if true {\n",
            "        let raw = r#\"first\n",
            "        indented  \n",
            "    \tsecond\n",
            "    \n",
            "    \"#;\n",
            "        let cooked = \"first\n",
            "      second\";\n",
            "    }\n",
            "}\n",
        );
        assert_eq!(
            unwrap(header, formatted).unwrap(),
            concat!(
                "  // crate: itertools=0.14  \n\n",
                "use itertools::Itertools;\n",
                "if true {\n",
                "    let raw = r#\"first\n",
                "    indented  \n",
                "\tsecond\n",
                "\n",
                "\"#;\n",
                "    let cooked = \"first\n",
                "  second\";\n",
                "}\n",
            ),
        );
    }

    #[test]
    fn wrapper_indents_literal_lines_and_keeps_final_comment_off_closing_brace() {
        let source = "// crate: regex=1\r\n\r\nlet raw = r\"one\n\n  two\"; // trailing";
        let (header, body) = split_header(source);
        assert_eq!(header, "// crate: regex=1\r\n\r\n");
        assert_eq!(
            wrap(header, body),
            concat!(
                "fn __aoc_format_snippet() {\n\n\n",
                "    let raw = r\"one\n",
                "    \n",
                "      two\"; // trailing\n",
                "}\n",
            ),
        );
    }
}
