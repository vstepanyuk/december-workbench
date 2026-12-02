//! Runs trusted local solutions in a temporary working directory, not a sandbox.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use directories::BaseDirs;
use futures_util::future::join3;
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};
use semver::VersionReq;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::timeout;

use crate::storage::{Language, Part};

pub(crate) mod autocomplete;
mod formatter;

pub(crate) use formatter::format_rust;

const COMPILE_TIMEOUT: Duration = Duration::from_secs(20);
const CARGO_COMPILE_TIMEOUT: Duration = Duration::from_secs(90);
const CASE_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_DENO_CASE_TIMEOUT: Duration = Duration::from_secs(30);
const LOG_BYTES: usize = 16 * 1024;
const ANSWER_BYTES: usize = 64 * 1024;
const SOLUTION_BINARY: &str = "aoc-solution";
const CARGO_TARGET_DIR: &str = "target";
const PYTHON_LAUNCHER: &str = r#"import runpy, sys
runpy.run_path(
    sys.argv.pop(1),
    init_globals={"INPUT": sys.stdin.buffer.read().decode("utf-8")},
    run_name="__main__",
)
"#;

#[derive(Debug)]
pub(crate) struct RunCase {
    pub(crate) input: String,
    pub(crate) expected: Option<String>,
}

#[derive(Debug)]
pub(crate) struct CaseResult {
    pub(crate) expected: Option<String>,
    pub(crate) answer: Result<String>,
    pub(crate) logs: String,
}

#[derive(Debug)]
pub(crate) struct RunReport {
    pub(crate) runtime: &'static str,
    pub(crate) cases: Vec<CaseResult>,
}

pub(crate) async fn run(
    language: Language,
    part: Part,
    source: String,
    cases: Vec<RunCase>,
) -> Result<RunReport> {
    let prepared = tokio::task::spawn_blocking(move || PreparedRun::new(language, source))
        .await
        .context("Could not prepare the local run")??;
    if matches!(prepared.runtime, Runtime::Rustc | Runtime::Cargo) {
        prepared.compile(part).await?;
    }

    let mut results = Vec::with_capacity(cases.len());
    for RunCase { input, expected } in cases {
        // Deno can spend the first case populating its shared npm cache.
        let limit = if matches!(prepared.runtime, Runtime::Deno) && results.is_empty() {
            FIRST_DENO_CASE_TIMEOUT
        } else {
            CASE_TIMEOUT
        };
        let (answer, logs) = prepared.run_case(&input, limit).await;
        results.push(CaseResult {
            expected,
            answer,
            logs,
        });
    }
    Ok(RunReport {
        runtime: prepared.runtime.name(),
        cases: results,
    })
}

#[derive(Clone, Copy)]
enum Runtime {
    Python,
    Node,
    Deno,
    Bun,
    Rustc,
    Cargo,
}

impl Runtime {
    fn name(self) -> &'static str {
        match self {
            Self::Python => "python3",
            Self::Node => "node",
            Self::Deno => "deno",
            Self::Bun => "bun",
            Self::Rustc => "rustc",
            Self::Cargo => "cargo",
        }
    }

    fn source_file(self) -> &'static str {
        match self {
            Self::Python => "solution.py",
            Self::Node | Self::Deno | Self::Bun => "solution.mjs",
            Self::Rustc | Self::Cargo => "solution.rs",
        }
    }

    fn source_wrapper(self) -> (&'static str, &'static str) {
        match self {
            Self::Python => ("", ""),
            Self::Rustc | Self::Cargo => (
                "fn main() -> ::std::io::Result<()> {\n    fn solution(#[allow(non_snake_case, unused_variables)] INPUT: &str) {\n",
                r"
    }

    let mut input = ::std::string::String::new();
    ::std::io::Read::read_to_string(&mut ::std::io::stdin().lock(), &mut input)?;
    solution(&input);
    Ok(())
}
",
            ),
            Self::Node | Self::Bun => (
                r#"const INPUT = new globalThis.TextDecoder("utf-8", { ignoreBOM: true })
    .decode((await import("node:fs")).readFileSync(0));
"#,
                "",
            ),
            Self::Deno => (
                r#"const INPUT = new globalThis.TextDecoder("utf-8", { ignoreBOM: true })
    .decode(await new globalThis.Response(globalThis.Deno.stdin.readable).arrayBuffer());
"#,
                "",
            ),
        }
    }
}

struct PreparedRun {
    runtime: Runtime,
    executable: PathBuf,
    search_path: OsString,
    _dir: TempDir,
    working_dir: PathBuf,
    binary: PathBuf,
}

impl PreparedRun {
    fn new(language: Language, source: String) -> Result<Self> {
        let dependencies = if matches!(language, Language::Rust) {
            crate_dependencies(&source)?
        } else {
            Vec::new()
        };
        let directories = runtime_directories();
        let (runtime, executable) =
            find_runtime(language, &source, !dependencies.is_empty(), &directories)?;
        let search_path = env::join_paths(directories).context("Could not set the runtime PATH")?;
        let dir = tempfile::tempdir().context("Could not create a temporary run directory")?;
        let working_dir = dir
            .path()
            .canonicalize()
            .context("Could not open the temporary run directory")?;
        let mut binary = if matches!(runtime, Runtime::Cargo) {
            write_cargo_manifest(&working_dir, runtime.source_file(), &dependencies)
                .context("Could not write the temporary Cargo manifest")?;
            working_dir.join(CARGO_TARGET_DIR).join("debug")
        } else {
            working_dir.clone()
        };
        binary.push(format!("{SOLUTION_BINARY}{}", env::consts::EXE_SUFFIX));
        let (prefix, suffix) = runtime.source_wrapper();
        let mut file = fs::File::create(working_dir.join(runtime.source_file()))
            .context("Could not create the temporary solution")?;
        file.write_all(prefix.as_bytes())
            .and_then(|()| file.write_all(source.as_bytes()))
            .and_then(|()| file.write_all(suffix.as_bytes()))
            .context("Could not write the temporary solution")?;
        Ok(Self {
            runtime,
            executable,
            search_path,
            _dir: dir,
            working_dir,
            binary,
        })
    }

    fn command(&self, executable: &Path) -> Command {
        local_command(executable, &self.working_dir, &self.search_path)
    }

    async fn compile(&self, part: Part) -> Result<()> {
        let mut command = self.command(&self.executable);
        let compiler = self.runtime.name();
        let limit = if matches!(self.runtime, Runtime::Cargo) {
            // The child does not inherit Cargo target environment overrides.
            command
                .args(["build", "--bin", SOLUTION_BINARY, "--target-dir"])
                .arg(self.working_dir.join(CARGO_TARGET_DIR));
            CARGO_COMPILE_TIMEOUT
        } else {
            command
                .args(["--edition=2024", self.runtime.source_file(), "-o"])
                .arg(&self.binary);
            COMPILE_TIMEOUT
        };
        let ProcessOutput {
            status,
            stdout,
            stderr,
        } = run_process(command, compiler, None, limit, LOG_BYTES).await;
        let error = match status {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => anyhow!("{compiler} exited with {status}"),
            Err(error) => error,
        };
        let mut message = format!(
            "Could not compile {}: {error:#}. Check that your Rust toolchain supports edition 2024.",
            part.label(),
        );
        stdout.append_to(&mut message, "stdout");
        stderr.append_to(&mut message, "stderr");
        Err(anyhow!(message))
    }

    async fn run_case(&self, input: &str, limit: Duration) -> (Result<String>, String) {
        let mut command = match self.runtime {
            Runtime::Rustc | Runtime::Cargo => self.command(&self.binary),
            _ => self.command(&self.executable),
        };
        match self.runtime {
            Runtime::Python => {
                command.args([
                    "-I",
                    "-u",
                    "-X",
                    "utf8",
                    "-c",
                    PYTHON_LAUNCHER,
                    self.runtime.source_file(),
                ]);
            }
            Runtime::Node => {
                command.arg(self.runtime.source_file());
            }
            Runtime::Deno => {
                // Remote module URLs use a different fetcher from the npm registry cache.
                // No permission grants, prompts, local node_modules, or lifecycle scripts.
                command
                    .args([
                        "run",
                        "--no-prompt",
                        "--no-config",
                        "--no-lock",
                        "--no-remote",
                        "--node-modules-dir=none",
                    ])
                    .arg(self.runtime.source_file());
            }
            Runtime::Bun => {
                command.args([
                    "run",
                    "--no-env-file",
                    "--no-install",
                    self.runtime.source_file(),
                ]);
            }
            Runtime::Rustc | Runtime::Cargo => {}
        }
        let ProcessOutput {
            status,
            stdout,
            stderr,
        } = run_process(
            command,
            self.runtime.name(),
            Some(input),
            limit,
            ANSWER_BYTES + 2, // Allow a final CRLF in addition to the answer.
        )
        .await;
        let status = status.and_then(|status| {
            ensure!(
                status.success(),
                "{} exited with {status}.",
                self.runtime.name()
            );
            Ok(())
        });
        let mut logs = String::new();
        if status.is_err() {
            stdout.append_to(&mut logs, "stdout");
        }
        stderr.append_to(&mut logs, "stderr");
        (status.and_then(|()| stdout.into_answer()), logs)
    }
}

fn local_command(executable: &Path, working_dir: &Path, search_path: &OsStr) -> Command {
    let mut command = Command::new(executable);
    // Forward local toolchain configuration, never the application's credentials or shell hooks.
    command
        .current_dir(working_dir)
        .env_clear()
        .envs(
            [
                "HOME",
                "USERPROFILE",
                "SystemRoot",
                "SystemDrive",
                "LOCALAPPDATA",
                "APPDATA",
                "CARGO_HOME",
                "RUSTUP_HOME",
                "RUSTUP_TOOLCHAIN",
                "SDKROOT",
                "DEVELOPER_DIR",
            ]
            .into_iter()
            .filter_map(|key| env::var_os(key).map(|value| (key, value))),
        )
        .env("PATH", search_path)
        .env("TMPDIR", working_dir)
        .env("TMP", working_dir)
        .env("TEMP", working_dir);
    command
}

fn leading_line_comments(source: &str) -> impl Iterator<Item = (usize, &str)> {
    // The header ends at the first line other than a blank or standalone // comment.
    source
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim_start()))
        .take_while(|(_, line)| line.is_empty() || line.starts_with("//"))
        .filter_map(|(line, comment)| Some((line, comment.strip_prefix("//")?.trim())))
}

fn crate_dependencies(source: &str) -> Result<Vec<(&str, VersionReq)>> {
    let mut dependencies = Vec::new();
    for (line, comment) in leading_line_comments(source) {
        let Some(dependency) = comment.strip_prefix("crate:") else {
            continue;
        };
        let (name, version) = dependency.split_once('=').with_context(|| {
            format!("Invalid crate directive on line {line}. Use // crate: name=version.")
        })?;
        let (name, version) = (name.trim(), version.trim());
        ensure!(
            name.len() <= 64
                && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "Invalid crates.io package name {name:?} on line {line}."
        );
        ensure!(
            !dependencies
                .iter()
                .any(|&(other, _)| same_crate_name(name, other)),
            "Duplicate crate directive for {name:?} on line {line}."
        );
        let version = ['"', '\'']
            .into_iter()
            .find_map(|quote| version.strip_prefix(quote)?.strip_suffix(quote))
            .unwrap_or(version);
        let requirement = VersionReq::parse(version).map_err(|error| {
            anyhow!("Invalid crates.io version for {name:?} on line {line}: {error}.")
        })?;
        dependencies.push((name, requirement));
    }
    Ok(dependencies)
}

fn same_crate_name(left: &str, right: &str) -> bool {
    fn normalize(byte: u8) -> u8 {
        if byte == b'-' {
            b'_'
        } else {
            byte.to_ascii_lowercase()
        }
    }
    left.bytes().map(normalize).eq(right.bytes().map(normalize))
}

fn write_cargo_manifest(
    working_dir: &Path,
    source_file: &str,
    dependencies: &[(&str, VersionReq)],
) -> io::Result<()> {
    let mut manifest = fs::File::create(working_dir.join("Cargo.toml"))?;
    writeln!(
        manifest,
        "[package]\nname = \"{SOLUTION_BINARY}\"\nedition = \"2024\"\npublish = false\n\
         \n[workspace]\n\n[[bin]]\nname = \"{SOLUTION_BINARY}\"\npath = \"{source_file}\"\n\
         \n[dependencies]"
    )?;
    for (name, requirement) in dependencies {
        // Names are validated ASCII and VersionReq serializes only semver syntax.
        writeln!(manifest, "{name} = \"{requirement}\"")?;
    }
    Ok(())
}

fn runtime_directories() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&path).filter(|path| path.is_absolute()));
    }
    for key in ["CARGO_HOME", "DENO_INSTALL", "BUN_INSTALL"] {
        if let Some(home) = env::var_os(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            paths.push(home.join("bin"));
        }
    }
    if let Some(base) = BaseDirs::new() {
        paths.extend(
            [
                ".cargo/bin",
                ".deno/bin",
                ".bun/bin",
                ".local/bin",
                ".linuxbrew/bin",
                "AppData/Local/Programs/nodejs",
            ]
            .map(|path| base.home_dir().join(path)),
        );
    }
    #[cfg(unix)]
    paths.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/opt/rustup/bin",
            "/usr/local/bin",
            "/usr/local/opt/rustup/bin",
            "/home/linuxbrew/.linuxbrew/bin",
            "/opt/local/bin",
            "/usr/bin",
            "/bin",
        ]
        .map(PathBuf::from),
    );
    #[cfg(windows)]
    {
        if let Some(program_files) = env::var_os("ProgramFiles") {
            paths.push(PathBuf::from(program_files).join("nodejs"));
        }
        if let Some(app_data) = env::var_os("APPDATA") {
            paths.push(PathBuf::from(app_data).join("npm"));
        }
    }
    paths
}

fn runtime_candidates(
    language: Language,
    source: &str,
    has_crates: bool,
) -> (&'static [Runtime], &'static str) {
    match language {
        Language::Python => (&[Runtime::Python], "Install Python 3 (python3)"),
        Language::JavaScript => {
            let use_deno = leading_line_comments(source).any(|(_, comment)| {
                comment.strip_prefix("runtime:").map(str::trim) == Some("deno")
            });
            if use_deno {
                (&[Runtime::Deno], "Install Deno to use // runtime: deno")
            } else {
                (
                    &[Runtime::Node, Runtime::Deno, Runtime::Bun],
                    "Install Node.js, Deno, or Bun",
                )
            }
        }
        Language::Rust if has_crates => (
            &[Runtime::Cargo],
            "Install a Rust toolchain with Cargo (edition 2024 or newer) to use // crate: directives",
        ),
        Language::Rust => (
            &[Runtime::Rustc],
            "Install a Rust toolchain with rustup (edition 2024 or newer)",
        ),
    }
}

fn find_runtime(
    language: Language,
    source: &str,
    has_crates: bool,
    paths: &[PathBuf],
) -> Result<(Runtime, PathBuf)> {
    let (candidates, help) = runtime_candidates(language, source, has_crates);
    for &runtime in candidates {
        if let Some(path) = find_executable(runtime.name(), paths) {
            return Ok((runtime, path));
        }
    }
    bail!(
        "{} runtime not found. {help}, add it to PATH, then run again.",
        language.label()
    )
}

fn find_executable(program: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    let filename = format!("{program}{}", env::consts::EXE_SUFFIX);
    #[cfg(windows)]
    let names = [filename, format!("{program}.cmd")];
    #[cfg(not(windows))]
    let names = [filename];
    // Do not resolve symlinks: rustup and other shims use argv[0].
    paths
        .iter()
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

struct RunningChild {
    child: Child,
    #[cfg(unix)]
    group: Option<Pid>,
}

impl RunningChild {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        let child = command.kill_on_drop(true).spawn()?;
        Ok(Self {
            #[cfg(unix)]
            group: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(Pid::from_raw),
            child,
        })
    }

    async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        // Once the leader is reaped its ID can be reused; don't signal the group again.
        #[cfg(unix)]
        {
            self.group = None;
        }
        Ok(status)
    }
}

#[cfg(unix)]
impl Drop for RunningChild {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            let _ = kill_process_group(group, Signal::KILL);
        }
        // Tokio's child guard also kills and reaps the direct child on a best-effort basis.
    }
}

struct ProcessOutput {
    status: Result<ExitStatus>,
    stdout: Capture,
    stderr: Capture,
}

async fn run_process(
    mut command: Command,
    program: &str,
    input: Option<&str>,
    limit: Duration,
    stdout_limit: usize,
) -> ProcessOutput {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = match RunningChild::spawn(&mut command)
        .with_context(|| format!("Could not start {program}. Check that it runs from a terminal."))
    {
        Ok(process) => process,
        Err(error) => {
            return ProcessOutput {
                status: Err(error),
                stdout: Capture::default(),
                stderr: Capture::default(),
            };
        }
    };
    let stdin = process.child.stdin.take();
    let stdout = process.child.stdout.take().expect("stdout was piped");
    let stderr = process.child.stderr.take().expect("stderr was piped");
    let mut out = Capture::default();
    let mut err = Capture::default();
    let status = timeout(limit, async {
        let (input_sent, stdout_read, stderr_read) = join3(
            send_input(stdin, input),
            out.drain(stdout, stdout_limit),
            err.drain(stderr, LOG_BYTES),
        )
        .await;
        // Wait only after draining: until reaped, the group can safely be killed on drop.
        let status = process
            .wait()
            .await
            .context("Could not wait for the local process")?;
        stdout_read.context("Could not read the process stdout")?;
        stderr_read.context("Could not read the process stderr")?;
        if status.success() {
            input_sent.context("Could not send all the input to the local process")?;
        }
        Ok(status)
    })
    .await;
    drop(process);
    let status = match status {
        Ok(result) => result,
        Err(_) => Err(anyhow!(
            "{program} exceeded the {}-second time limit.",
            limit.as_secs()
        )),
    };
    ProcessOutput {
        status,
        stdout: out,
        stderr: err,
    }
}

async fn send_input(stdin: Option<ChildStdin>, input: Option<&str>) -> io::Result<()> {
    if let (Some(mut stdin), Some(input)) = (stdin, input) {
        stdin.write_all(input.as_bytes()).await?;
    }
    Ok(())
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Capture {
    async fn drain(&mut self, mut stream: impl AsyncRead + Unpin, limit: usize) -> io::Result<()> {
        let mut buf = [0; 4096];
        loop {
            let count = stream.read(&mut buf).await?;
            if count == 0 {
                return Ok(());
            }
            let keep = count.min(limit - self.bytes.len());
            self.bytes.extend_from_slice(&buf[..keep]);
            self.truncated |= count > keep;
        }
    }

    fn append_to(&self, logs: &mut String, stream: &str) {
        if self.bytes.is_empty() {
            return;
        }
        if !logs.is_empty() {
            logs.push_str("\n\n");
        }
        let bytes = &self.bytes[..self.bytes.len().min(LOG_BYTES)];
        let _ = write!(logs, "{stream}:\n{}", String::from_utf8_lossy(bytes));
        if self.truncated || self.bytes.len() > LOG_BYTES {
            logs.push_str("\n[output truncated]");
        }
    }

    fn into_answer(mut self) -> Result<String> {
        ensure!(
            !self.bytes.is_empty(),
            "No answer printed. Print your answer to stdout and write debug messages to stderr."
        );
        let line_ending = match self.bytes.as_slice() {
            [.., b'\r', b'\n'] => 2,
            [.., b'\n'] => 1,
            _ => 0,
        };
        let len = self.bytes.len() - line_ending;
        ensure!(
            !self.truncated && len <= ANSWER_BYTES,
            "The answer exceeds the {ANSWER_BYTES}-byte limit. Print a shorter answer and write debug messages to stderr."
        );
        self.bytes.truncate(len);
        String::from_utf8(self.bytes).context("The solution answer must be UTF-8 text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_crate_directives_accept_cargo_requirements_in_the_header() {
        let source = "\r\n // comments can precede directives\r\n\
                      // crate: itertools = \"=0.14.0\"\r\n\
                      // crate: regex = >= 1.4, < 2\r\n\
                      println!(\"hello\");\r\n\
                      // crate: invalid/nope\r\n";
        let dependencies = crate_dependencies(source).unwrap();
        let [(first_name, first_version), (second_name, second_version)] = dependencies.as_slice()
        else {
            panic!("expected both declared crates, got {dependencies:?}");
        };
        assert_eq!((*first_name, *second_name), ("itertools", "regex"));
        assert!(first_version.matches(&semver::Version::new(0, 14, 0)));
        assert!(!first_version.matches(&semver::Version::new(0, 14, 1)));
        assert!(second_version.matches(&semver::Version::new(1, 8, 0)));
        assert!(!second_version.matches(&semver::Version::new(2, 0, 0)));
    }

    #[test]
    fn rust_crate_errors_report_the_directive_line() {
        for (directive, diagnostic) in [
            ("// crate: serde", "Invalid crate directive"),
            ("// crate: 2serde=1", "Invalid crates.io package name"),
            (
                "// crate: serde = { path = \"../\" }",
                "Invalid crates.io version",
            ),
            (
                "// crate: serde = '1' # injected",
                "Invalid crates.io version",
            ),
            (
                "// crate: serde = https://example.com/serde",
                "Invalid crates.io version",
            ),
        ] {
            let source = format!("// header\n\n{directive}");
            let error = crate_dependencies(&source).unwrap_err().to_string();
            assert!(
                error.contains(diagnostic) && error.contains("line 3"),
                "{error}"
            );
        }

        let error = crate_dependencies("// crate: Foo-bar=1\n// crate: foo_bar=2")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Duplicate") && error.contains("line 2"),
            "{error}"
        );
    }

    #[test]
    fn rust_crate_directives_ignore_block_comments_and_embedded_strings() {
        for source in [
            "/*\n// crate: bad\n*/",
            "let text = r#\"\n// crate: bad\n\"#;",
            "/// crate: bad\n//! crate: bad\n// text // crate: bad",
        ] {
            assert!(crate_dependencies(source).unwrap().is_empty(), "{source}");
        }
    }

    #[test]
    fn deno_directive_bypasses_the_default_javascript_fallback_order() {
        let candidates = |source| runtime_candidates(Language::JavaScript, source, false).0;
        assert!(matches!(
            candidates("\n// comment\n // runtime: deno\nimport 'npm:lodash'"),
            [Runtime::Deno]
        ));
        for source in [
            "import 'npm:lodash';",
            "/*\n// runtime: deno\n*/",
            "const s = `\n// runtime: deno\n`;",
            "doWork();\n// runtime: deno",
        ] {
            assert!(
                matches!(
                    candidates(source),
                    [Runtime::Node, Runtime::Deno, Runtime::Bun]
                ),
                "{source}"
            );
        }
    }
}
