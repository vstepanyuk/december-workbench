//! Local persistence for fetched Advent of Code data and work in progress.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::aoc::{CalendarDay, Puzzle, Session, Stars};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct Day {
    pub(crate) year: u16,
    pub(crate) day: u8,
}

/// The workspace's local light or dark appearance preference.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) enum Language {
    JavaScript,
    Python,
    #[default]
    Rust,
}

impl Language {
    pub(crate) const ALL: [Self; 3] = [Self::JavaScript, Self::Python, Self::Rust];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::JavaScript => "JavaScript",
            Self::Python => "Python",
            Self::Rust => "Rust",
        }
    }

    pub(crate) fn grammar(self) -> &'static str {
        match self {
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }

    pub(crate) fn filename(self) -> &'static str {
        match self {
            Self::JavaScript => "solution.js",
            Self::Python => "solution.py",
            Self::Rust => "solution.rs",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum Part {
    One,
    Two,
}

impl Part {
    pub(crate) const ALL: [Self; 2] = [Self::One, Self::Two];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::One => "Part 1",
            Self::Two => "Part 2",
        }
    }
}

/// Durable per-session submission history. Attempts contain hashes, never raw answers.
#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct SubmissionLedger {
    pub(crate) attempts: BTreeSet<String>,
    /// Deadline as time elapsed since the Unix epoch.
    pub(crate) cooldown_until: Option<Duration>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Fixture {
    pub(crate) input: String,
    pub(crate) expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expected_part2: Option<String>,
}

impl Fixture {
    pub(crate) fn expected(&self, part: Part) -> Option<&str> {
        match part {
            Part::One => self.expected.as_deref(),
            Part::Two => self.expected_part2.as_deref(),
        }
    }

    pub(crate) fn set_expected(&mut self, part: Part, text: String) {
        let expected = match part {
            Part::One => &mut self.expected,
            Part::Two => &mut self.expected_part2,
        };
        *expected = Some(text);
    }
}

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "aoc-client";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "adventofcode.com/session";
/// Security Framework's `errSecItemNotFound` status.
#[cfg(target_os = "macos")]
const KEYCHAIN_ITEM_NOT_FOUND: i32 = -25300;

#[cfg(windows)]
mod windows_credentials {
    use std::{io, ptr, ptr::NonNull, slice, str};

    use anyhow::{Context, Result, ensure};
    use windows_sys::Win32::{
        Foundation::ERROR_NOT_FOUND,
        Security::Credentials::{
            CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
            CREDENTIALW, CredFree, CredReadW, CredWriteW,
        },
    };

    use crate::aoc::Session;

    const INVALID_SESSION: &str = "invalid Advent of Code session in Windows Credential Manager; paste your session cookie again";

    pub(super) struct CredentialTarget(Vec<u16>);

    impl CredentialTarget {
        pub(super) fn session() -> Self {
            Self::new("aoc-client:adventofcode.com/session")
        }

        fn new(name: &str) -> Self {
            Self(name.encode_utf16().chain([0]).collect())
        }

        pub(super) fn load(&self) -> Result<Option<Session>> {
            let mut raw = ptr::null_mut();
            // SAFETY: The target is NUL-terminated UTF-16 and `raw` is a writable out-pointer.
            if unsafe { CredReadW(self.0.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                    return Ok(None);
                }
                return Err(error).context(
                    "could not read the Advent of Code session from Windows Credential Manager",
                );
            }
            let credential = Credential(NonNull::new(raw).context(INVALID_SESSION)?);
            let secret = str::from_utf8(credential.blob()?).context(INVALID_SESSION)?;
            Session::parse(secret).map(Some).context(INVALID_SESSION)
        }

        pub(super) fn save(&self, session: &Session) -> Result<()> {
            self.write_blob(session.secret().as_bytes())
        }

        fn write_blob(&self, bytes: &[u8]) -> Result<()> {
            ensure!(
                bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
                "Advent of Code session exceeds the Windows Credential Manager size limit"
            );
            let credential = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: self.0.as_ptr().cast_mut(),
                CredentialBlobSize: bytes.len() as u32,
                CredentialBlob: if bytes.is_empty() {
                    ptr::null_mut()
                } else {
                    bytes.as_ptr().cast_mut()
                },
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..CREDENTIALW::default()
            };
            // SAFETY: CredWriteW only reads the struct and its input buffers during the call.
            // The target is NUL-terminated; the blob is null when empty, or valid for its size.
            if unsafe { CredWriteW(&credential, 0) } == 0 {
                return Err(io::Error::last_os_error()).context(
                    "could not save the Advent of Code session in Windows Credential Manager",
                );
            }
            Ok(())
        }
    }

    // Owns the entire allocation returned by CredReadW, including the blob.
    struct Credential(NonNull<CREDENTIALW>);

    impl Credential {
        fn blob(&self) -> Result<&[u8]> {
            // SAFETY: Successful CredReadW returned an initialized CREDENTIALW that we still own.
            let credential = unsafe { self.0.as_ref() };
            let size = credential.CredentialBlobSize;
            ensure!(
                (1..=CRED_MAX_CREDENTIAL_BLOB_SIZE).contains(&size)
                    && !credential.CredentialBlob.is_null(),
                INVALID_SESSION
            );
            // SAFETY: CredReadW guarantees that the byte buffer is part of the same allocation
            // and readable for CredentialBlobSize bytes. The borrow cannot outlive this owner.
            Ok(unsafe { slice::from_raw_parts(credential.CredentialBlob, size as usize) })
        }
    }

    impl Drop for Credential {
        fn drop(&mut self) {
            // SAFETY: We own this unfreed allocation from CredReadW. Only this guard frees it.
            unsafe { CredFree(self.0.as_ptr().cast()) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::Security::Credentials::CredDeleteW;

        struct TestCredential(CredentialTarget);

        impl Drop for TestCredential {
            fn drop(&mut self) {
                let target = &self.0;
                // SAFETY: The target buffer is NUL-terminated UTF-16 and live for the call.
                let _ = unsafe { CredDeleteW(target.0.as_ptr(), CRED_TYPE_GENERIC, 0) };
            }
        }

        #[test]
        fn windows_credential_round_trip_and_rejects_malformed_blobs() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let suffix = dir
                .path()
                .file_name()
                .context("missing test directory name")?;
            let test = TestCredential(CredentialTarget::new(&format!(
                "aoc-client-test:{}",
                suffix.to_string_lossy()
            )));
            let target = &test.0;
            assert!(target.load()?.is_none());
            target.save(&Session::parse(&"ab".repeat(64))?)?;
            let replacement = Session::parse(&"cd".repeat(64))?;
            target.save(&replacement)?;
            let restored = target.load()?.context("missing saved session")?;
            assert!(restored.secret() == replacement.secret());

            for bytes in [&[][..], b"\xff", b"not a session"] {
                target.write_blob(bytes)?;
                assert!(target.load().is_err(), "accepted a malformed credential");
            }
            Ok(())
        }
    }
}

/// Shared handle to the app's local data directory; I/O methods are blocking.
#[derive(Clone, Debug)]
pub(crate) struct Store {
    root: Arc<Path>,
}

impl Store {
    pub(crate) fn new() -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "aoc-client")
            .context("could not locate the local application data directory")?;
        Ok(Self {
            root: Arc::from(dirs.data_local_dir()),
        })
    }

    pub(crate) fn appearance(&self) -> Result<Option<Appearance>> {
        read_json(&self.root.join("appearance.json"))
    }

    pub(crate) fn save_appearance(&self, appearance: Appearance) -> Result<()> {
        write_json(&self.root.join("appearance.json"), &appearance)
    }

    pub(crate) fn submission_ledger(&self, session: &Session) -> Result<SubmissionLedger> {
        Ok(read_json(&self.submission_file(session))?.unwrap_or_default())
    }

    pub(crate) fn save_submission_ledger(
        &self,
        session: &Session,
        ledger: &SubmissionLedger,
    ) -> Result<()> {
        write_json(&self.submission_file(session), ledger)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn load_session(&self) -> Result<Option<Session>> {
        use security_framework::passwords::{PasswordOptions, generic_password};

        let options = PasswordOptions::new_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT);
        let bytes = match generic_password(options) {
            Ok(bytes) => bytes,
            Err(error) if error.code() == KEYCHAIN_ITEM_NOT_FOUND => return Ok(None),
            Err(error) => {
                return Err(error)
                    .context("could not read the Advent of Code session from Keychain");
            }
        };
        let secret =
            std::str::from_utf8(&bytes).context("invalid Advent of Code session in Keychain")?;
        Session::parse(secret)
            .map(Some)
            .context("invalid Advent of Code session in Keychain")
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn save_session(&self, session: &Session) -> Result<()> {
        security_framework::passwords::set_generic_password(
            KEYCHAIN_SERVICE,
            KEYCHAIN_ACCOUNT,
            session.secret().as_bytes(),
        )
        .context("could not save the Advent of Code session in Keychain")
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) fn load_session(&self) -> Result<Option<Session>> {
        read_text(&self.root.join("session"))?
            .as_deref()
            .map(Session::parse)
            .transpose()
            .context("invalid stored Advent of Code session")
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) fn save_session(&self, session: &Session) -> Result<()> {
        // NamedTempFile creates the replacement with mode 0600, subject to umask.
        write_text(&self.root.join("session"), session.secret())
    }

    #[cfg(windows)]
    pub(crate) fn load_session(&self) -> Result<Option<Session>> {
        windows_credentials::CredentialTarget::session().load()
    }

    #[cfg(windows)]
    pub(crate) fn save_session(&self, session: &Session) -> Result<()> {
        windows_credentials::CredentialTarget::session().save(session)
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn load_session(&self) -> Result<Option<Session>> {
        anyhow::bail!("Advent of Code session storage is not supported on this platform")
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn save_session(&self, _session: &Session) -> Result<()> {
        anyhow::bail!("Advent of Code session storage is not supported on this platform")
    }

    pub(crate) fn events(&self) -> Result<Option<Vec<u16>>> {
        read_json(&self.root.join("cache/events.json"))
    }

    pub(crate) fn save_events(&self, years: &[u16]) -> Result<()> {
        write_json(&self.root.join("cache/events.json"), years)
    }

    pub(crate) fn calendar(
        &self,
        session: &Session,
        year: u16,
    ) -> Result<Option<Vec<CalendarDay>>> {
        if let Some(days) = read_json(&self.calendar_file(session, year))? {
            return Ok(Some(days));
        }

        // The old shared cache knows which days are available, but not who solved them.
        let legacy = self.root.join(format!("cache/days-{year}.json"));
        Ok(read_json::<Vec<u8>>(&legacy)?.map(|days| {
            days.into_iter()
                .map(|day| CalendarDay {
                    day,
                    stars: Stars::None,
                })
                .collect()
        }))
    }

    pub(crate) fn save_calendar(
        &self,
        session: &Session,
        year: u16,
        days: &[CalendarDay],
    ) -> Result<()> {
        write_json(&self.calendar_file(session, year), days)
    }

    pub(crate) fn puzzle(&self, session: &Session, day: Day) -> Result<Option<Puzzle>> {
        read_json(&self.private_day_file(session, day, "puzzle.json"))
    }

    pub(crate) fn save_puzzle(&self, session: &Session, day: Day, puzzle: &Puzzle) -> Result<()> {
        write_json(&self.private_day_file(session, day, "puzzle.json"), puzzle)
    }

    pub(crate) fn input(&self, session: &Session, day: Day) -> Result<Option<String>> {
        read_text(&self.private_day_file(session, day, "input.txt"))
    }

    pub(crate) fn save_input(&self, session: &Session, day: Day, input: &str) -> Result<()> {
        write_text(&self.private_day_file(session, day, "input.txt"), input)
    }

    pub(crate) fn code(&self, day: Day, language: Language, part: Part) -> Result<Option<String>> {
        read_text(&self.code_file(day, language, part))
    }

    pub(crate) fn save_code(
        &self,
        day: Day,
        language: Language,
        part: Part,
        code: &str,
    ) -> Result<()> {
        write_text(&self.code_file(day, language, part), code)
    }

    pub(crate) fn fixtures(&self, day: Day) -> Result<Vec<Fixture>> {
        Ok(read_json(&self.local_day_file(day, "fixtures.json"))?.unwrap_or_default())
    }

    pub(crate) fn save_fixtures(&self, day: Day, fixtures: &[Fixture]) -> Result<()> {
        write_json(&self.local_day_file(day, "fixtures.json"), fixtures)
    }

    fn code_file(&self, day: Day, language: Language, part: Part) -> PathBuf {
        match part {
            Part::One => self.local_day_file(day, language.filename()),
            Part::Two => {
                let mut path = self.local_day_file(day, "part2");
                path.push(language.filename());
                path
            }
        }
    }

    fn account_cache_dir(&self, session: &Session) -> PathBuf {
        let mut dir = self.root.join("cache/accounts");
        dir.push(session.cache_scope());
        dir
    }

    fn calendar_file(&self, session: &Session, year: u16) -> PathBuf {
        let mut dir = self.account_cache_dir(session);
        dir.push(format!("calendar-{year}.json"));
        dir
    }

    fn private_day_file(&self, session: &Session, day: Day, name: &str) -> PathBuf {
        day_file(self.account_cache_dir(session), day, name)
    }

    fn submission_file(&self, session: &Session) -> PathBuf {
        self.root
            .join("submissions")
            .join(format!("{}.json", session.cache_scope()))
    }

    fn local_day_file(&self, day: Day, name: &str) -> PathBuf {
        day_file(self.root.join("workbench"), day, name)
    }
}

fn day_file(mut dir: PathBuf, Day { year, day }: Day, name: &str) -> PathBuf {
    dir.push(format!("{year}-{day:02}"));
    dir.push(name);
    dir
}

fn optional_read<T>(result: io::Result<T>, path: &Path) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn read_text(path: &Path) -> Result<Option<String>> {
    optional_read(fs::read_to_string(path), path)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    optional_read(fs::read(path), path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .with_context(|| format!("could not decode {}", path.display()))
        })
        .transpose()
}

fn write_text(path: &Path, text: &str) -> Result<()> {
    write_atomic(path, |file| Ok(file.write_all(text.as_bytes())?))
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, |file| {
        let mut buffer = BufWriter::new(file);
        serde_json::to_writer(&mut buffer, value)?;
        buffer.flush()?;
        Ok(())
    })
}

fn write_atomic(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let dir = path
        .parent()
        .expect("storage paths have a parent directory");
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let mut temporary = NamedTempFile::new_in(dir)
        .with_context(|| format!("could not create a temporary file in {}", dir.display()))?;
    write(temporary.as_file_mut())
        .with_context(|| format!("could not write {}", path.display()))?;
    temporary
        .as_file()
        .sync_all()
        .with_context(|| format!("could not sync {}", path.display()))?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Day = Day { year: 2024, day: 1 };
    const NEXT_DAY: Day = Day { day: 2, ..DAY };
    const NEXT_YEAR: Day = Day { year: 2025, ..DAY };
    const EXACT_TEXT: &str = "  tést\r\n\n\t末\0\r\n  ";

    #[test]
    fn private_cache_isolated_by_session_year_and_day() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            root: Arc::from(dir.path()),
        };
        let first = Session::parse(&"ab".repeat(64))?;
        let other = Session::parse(&"cd".repeat(64))?;
        let puzzle = Puzzle {
            title: "Day 1: Example".into(),
            html: "<article>é &amp; 世界</article>\n".into(),
            parts: 2,
        };
        store.save_input(&first, DAY, EXACT_TEXT)?;
        store.save_puzzle(&first, DAY, &puzzle)?;

        for (session, day) in [(&other, DAY), (&first, NEXT_DAY), (&first, NEXT_YEAR)] {
            assert!(store.input(session, day)?.is_none());
            assert!(store.puzzle(session, day)?.is_none());
        }
        store.save_input(&other, DAY, "different input")?;
        store.save_puzzle(
            &other,
            DAY,
            &Puzzle {
                title: "Day 1: Different example".into(),
                html: "<article>different</article>".into(),
                parts: 1,
            },
        )?;

        assert_eq!(store.input(&first, DAY)?.as_deref(), Some(EXACT_TEXT));
        let restored = store
            .puzzle(&first, DAY)?
            .context("missing cached puzzle")?;
        assert_eq!(restored.title, puzzle.title);
        assert_eq!(restored.html, puzzle.html);
        assert_eq!(restored.parts, puzzle.parts);
        Ok(())
    }

    #[test]
    fn local_artifacts_isolated_by_day_language_and_part() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            root: Arc::from(dir.path()),
        };
        let day_dir = dir.path().join("workbench/2024-01");
        fs::create_dir_all(&day_dir)?;
        let legacy_file = day_dir.join("solution.rs");
        let legacy_source = "a longer previous draft";
        fs::write(&legacy_file, legacy_source)?;
        assert_eq!(
            store.code(DAY, Language::Rust, Part::One)?.as_deref(),
            Some(legacy_source)
        );
        assert!(store.code(DAY, Language::Rust, Part::Two)?.is_none());
        store.save_code(DAY, Language::Rust, Part::Two, "// Part 2 Rust\n")?;
        assert_eq!(fs::read_to_string(&legacy_file)?, legacy_source);
        assert_eq!(
            fs::read_to_string(day_dir.join("part2/solution.rs"))?,
            "// Part 2 Rust\n"
        );

        let scripts = [
            (Language::Rust, Part::One, EXACT_TEXT),
            (Language::JavaScript, Part::One, "\t// Part 1 JS\n"),
            (Language::JavaScript, Part::Two, "\t// Part 2 JS\n"),
            (Language::Python, Part::One, "\t# Part 1 Python\n"),
            (Language::Python, Part::Two, "\t# Part 2 Python\n"),
        ];
        for (language, part, code) in scripts {
            store.save_code(DAY, language, part, code)?;
        }
        let fixtures = [
            Fixture {
                input: EXACT_TEXT.into(),
                expected: None,
                expected_part2: Some(EXACT_TEXT.into()),
            },
            Fixture {
                input: "\n".into(),
                expected: Some(String::new()),
                expected_part2: None,
            },
        ];
        store.save_fixtures(DAY, &fixtures)?;

        for (language, part, code) in scripts {
            assert_eq!(store.code(DAY, language, part)?.as_deref(), Some(code));
        }
        assert_eq!(
            store.code(DAY, Language::Rust, Part::Two)?.as_deref(),
            Some("// Part 2 Rust\n")
        );
        assert_eq!(store.fixtures(DAY)?, fixtures);
        for day in [NEXT_DAY, NEXT_YEAR] {
            for language in Language::ALL {
                for part in Part::ALL {
                    assert!(store.code(day, language, part)?.is_none());
                }
            }
            assert!(store.fixtures(day)?.is_empty());
        }

        store.save_fixtures(DAY, &fixtures[1..])?;
        assert_eq!(store.fixtures(DAY)?, fixtures[1..]);
        store.save_fixtures(DAY, &[])?;
        assert!(store.fixtures(DAY)?.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_fixture_keeps_part_one_when_part_two_is_added() -> Result<()> {
        let legacy = serde_json::json!({"input": "sample\n", "expected": "7"});
        let mut fixture: Fixture = serde_json::from_value(legacy.clone())?;
        assert_eq!(fixture.expected(Part::One), Some("7"));
        assert_eq!(fixture.expected(Part::Two), None);
        assert_eq!(serde_json::to_value(&fixture)?, legacy);

        fixture.set_expected(Part::Two, "12".into());
        assert_eq!(
            serde_json::to_value(&fixture)?,
            serde_json::json!({"input": "sample\n", "expected": "7", "expected_part2": "12"})
        );
        Ok(())
    }

    #[test]
    fn shared_events_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            root: Arc::from(dir.path()),
        };
        assert!(store.events()?.is_none());
        store.save_events(&[2025, 2024])?;

        assert_eq!(store.events()?.as_deref(), Some(&[2025, 2024][..]));
        Ok(())
    }

    #[test]
    fn calendar_progress_stays_private_and_legacy_days_remain_available() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            root: Arc::from(dir.path()),
        };
        let first = Session::parse(&"ab".repeat(64))?;
        let other = Session::parse(&"cd".repeat(64))?;
        let year = DAY.year;

        let cache_dir = dir.path().join("cache");
        fs::create_dir(&cache_dir)?;
        let legacy_file = cache_dir.join(format!("days-{year}.json"));
        let legacy_json = "[1,3]";
        fs::write(&legacy_file, legacy_json)?;
        let legacy_days = [1, 3].map(|day| CalendarDay {
            day,
            stars: Stars::None,
        });
        let completed = vec![
            CalendarDay {
                day: 1,
                stars: Stars::Two,
            },
            CalendarDay {
                day: 3,
                stars: Stars::One,
            },
        ];

        store.save_calendar(&first, year, &completed)?;
        assert_eq!(
            store.calendar(&other, year)?.as_deref(),
            Some(legacy_days.as_slice())
        );
        assert!(store.calendar(&first, NEXT_YEAR.year)?.is_none());

        store.save_calendar(&other, year, &[])?;
        assert_eq!(store.calendar(&other, year)?, Some(Vec::new()));
        assert_eq!(store.calendar(&first, year)?, Some(completed));
        assert_eq!(fs::read_to_string(legacy_file)?, legacy_json);
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_session_file_is_private_when_replaced() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let store = Store {
            root: Arc::from(dir.path()),
        };
        let first = Session::parse(&"ab".repeat(64))?;
        let other = Session::parse(&"cd".repeat(64))?;
        assert!(store.load_session()?.is_none());
        store.save_session(&first)?;
        store.save_session(&other)?;
        let current = store.load_session()?.context("missing saved session")?;
        assert_eq!(current.secret(), other.secret());
        assert_eq!(
            fs::metadata(dir.path().join("session"))?
                .permissions()
                .mode()
                & 0o077,
            0
        );
        Ok(())
    }
}
