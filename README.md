# December Workbench

December Workbench is a native desktop app for [Advent of Code](https://adventofcode.com/). Browse the calendar, turn examples from the puzzle description into tests, and write and run Rust, Python, or JavaScript solutions without leaving the app. Review your answer before sending it to Advent of Code.

## Install from GitHub Releases

Open the [latest GitHub release](https://github.com/vstepanyuk/december-workbench/releases/latest). Under **Assets**, download the archive for your platform, not the GitHub-generated source archive. Each archive has a matching `.sha256` file.

| Platform | Archive | Unpack and launch |
| --- | --- | --- |
| macOS, Apple silicon | `december-workbench-macos-arm64.zip` | Unzip, move `December Workbench.app` to Applications, and open it in Finder. |
| macOS, Intel | `december-workbench-macos-x64.zip` | Unzip, move `December Workbench.app` to Applications, and open it in Finder. |
| Linux, x64 | `december-workbench-linux-x64.tar.gz` | Extract with `tar -xzf december-workbench-linux-x64.tar.gz`, then run `./aoc-client` from the extracted location. |
| Windows, x64 | `december-workbench-windows-x64.zip` | Extract All, then open `aoc-client.exe` from the extracted folder. |

The macOS app has no Developer ID signature or notarization, so Gatekeeper may block it. Verify the download before opening it, or build from source. The Linux archive targets Ubuntu 24.04 and needs a graphical Wayland or X11 session with a working Vulkan driver.

At first launch, follow the **Connect Advent of Code** screen in the app, then choose a year and day. No puzzle descriptions, inputs, or answers are bundled; the app fetches puzzle data from Advent of Code.

## Run your solution

Install a runtime for the language you want to use. Runtime and autocomplete tools are not bundled. Make their executables available on the app’s `PATH`, then restart the app after installing them.

| Language | Runtime | Optional autocomplete |
| --- | --- | --- |
| Rust | A Rust toolchain that supports edition 2024; Cargo is needed for crates | `rust-analyzer` with `cargo` and `rustc` |
| Python | Python 3 (`python3`) | `pyright-langserver` or `basedpyright-langserver` |
| JavaScript | Node.js, Deno, or Bun (in that order by default) | TypeScript 7 (`tsc`) or `typescript-language-server` with TypeScript 5/6 for Node.js or Bun; built-in `deno lsp` for Deno |

- **Rust dependencies:** Add a header comment such as `// crate: itertools=0.14` before any code, one per crates.io dependency. Workbench uses Cargo for solutions with these directives.
- **JavaScript dependencies with Deno:** Put `// runtime: deno` before any code to select Deno for both runs and completions, even if Node.js is installed. Use `npm:` imports for npm packages, for example `import _ from "npm:lodash@4.17.21";`. Remote URL imports are disabled for runs.

The editor supplies the selected input as `INPUT`. Print the answer to standard output. **Run Tests** uses the saved example inputs and compares the output with the expected answers for the selected part. **Run Input** uses your personal puzzle input and displays the result for review; it does not submit anything. Check the part and the answer, then choose **Submit Answer** only if you intend to send it. If you edit the solution, run it again before submitting.

## Record a quick walkthrough

Connect off camera and start on **2021 → Day 01 → Part 1**, with Rust selected and the **Description** pane visible. Paste this into the solution editor before recording:

```rust
fn count_increases(input: &str) -> Result<usize, std::num::ParseIntError> {
    let mut previous = None;
    let mut count = 0;
    for line in input.lines() {
        let current = line.parse::<u32>()?;
        if previous.is_some_and(|last| current > last) {
            count += 1;
        }
        previous = Some(current);
    }
    Ok(count)
}

match count_increases(INPUT) {
    Ok(answer) => println!("{answer}"),
    Err(error) => eprintln!("Invalid reading: {error}"),
}
```

1. **Capture the example.** Drag over just the example input in **Description**. In the selection menu, choose **Save as test input**. Note its number in **Test cases** (`Test 1` if it is the first).
2. **Attach the expected answer.** Return to **Description**, select only the example’s final answer, and choose **Set expected output for test 1 · Part 1** (use the actual test number if different). Briefly open **Test cases** and expand that test so the **Part 1 expected output** label is visible.
3. **Show the pass.** Choose **Run Tests** and pause on the `Pass` result for the captured test.
4. **Review, don’t submit.** Choose **Run Input**, pause on the **Answer** panel, and end the recording without clicking **Submit Answer**.

Keep the cursor and action labels visible. Crop or blur puzzle text, example values, personal inputs and answers, and account details before sharing the recording.

## Local data and trust

Workbench saves your solutions and test cases locally and caches downloaded puzzle data in the app’s local data directory. It stores the Advent of Code session credential in macOS Keychain, Windows Credential Manager, or an owner-only local file on Linux. Treat the credential like a password: never share it in screenshots, logs, or issue reports. Do not publish the app’s data directory or personal puzzle inputs.

Solutions, runtime tools, and language servers run as local subprocesses, not in an app sandbox. Run only code and dependencies you trust.

## Build from source

Install [stable Rust and Cargo](https://rust-lang.org/tools/install/) and follow the [official GPUI Kit 0.12 desktop build prerequisites](https://github.com/longbridge/gpui-kit/blob/v0.12.0/website/docs/installation.md): Xcode Command Line Tools on macOS, the native development packages on Linux, and Visual Studio C++ Build Tools, a Windows SDK, CMake, and the MSVC Rust toolchain on Windows. From the repository root:

```sh
cargo run --locked --release --bin aoc-client
```

## Cut a release

The GitHub Actions release workflow is configured to package Apple silicon and Intel macOS, x64 Linux, and x64 Windows builds. In **Actions**, run it manually to build and package all targets without publishing. To publish the archives and their checksums as a GitHub release, push a `v*` tag (for example, `v0.1.0`).
