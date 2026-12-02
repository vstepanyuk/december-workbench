use std::{fmt::Write as _, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use jiff::{Timestamp, tz};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode, Url,
    header::{CONTENT_TYPE, COOKIE, HeaderValue, RETRY_AFTER},
    redirect::Policy,
};
use scraper::{ElementRef, Html, Node, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex, MutexGuard},
    time::{Instant, sleep_until},
};

use crate::storage::{Day, Part};

pub(crate) const ANSWER_CLASS: &str = "puzzle-answer";

const ORIGIN: &str = "https://adventofcode.com";
const USER_AGENT: &str = concat!(
    "aoc-client/",
    env!("CARGO_PKG_VERSION"),
    " (December Workbench; https://github.com/vstepanyuk/december-workbench; contact@vitaliy.dev)",
);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_GAP: Duration = Duration::from_secs(5);
const RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(180);
const HTML: &str = "text/html";
const PLAIN_TEXT: &str = "text/plain";
const COOKIE_PREFIX: &str = "session=";
const SESSION_HEX_LEN: usize = 128;
const FIRST_EVENT: u16 = 2015;
const DAYS: std::ops::RangeInclusive<u8> = 1..=25;
const SIGN_IN_AGAIN: &str =
    "Advent of Code did not accept the session. Sign in with a current cookie";

/// Advent of Code's release clock is fixed at midnight EST, even when the device is elsewhere.
pub(crate) fn latest_event_year(at: Timestamp) -> u16 {
    let date = at.to_zoned_datetime(tz::TimeZone::fixed(tz::offset(-5)));
    let year = if date.month() == 12 {
        date.year()
    } else {
        date.year() - 1
    };
    u16::try_from(year).unwrap_or_default().max(FIRST_EVENT)
}

// All handles share one gate, including independently constructed clients.
static NEXT_REQUEST_AT: Mutex<Option<Instant>> = Mutex::const_new(None);

struct RequestSlot<'a>(MutexGuard<'a, Option<Instant>>);

impl<'a> RequestSlot<'a> {
    async fn acquire(gate: &'a Mutex<Option<Instant>>) -> Self {
        let next = gate.lock().await;
        if let Some(deadline) = *next
            && deadline > Instant::now()
        {
            sleep_until(deadline).await;
        }
        Self(next)
    }

    fn observe_rate_limit(
        &mut self,
        header: Option<&HeaderValue>,
        wall_time: Timestamp,
    ) -> Option<Duration> {
        let delay = retry_after_delay(header, wall_time);
        let now = Instant::now();
        let deadline = delay.and_then(|delay| now.checked_add(delay));
        *self.0 = Some(deadline.unwrap_or_else(|| now + RATE_LIMIT_FALLBACK));
        // An unusable header leaves the submission layer to choose its own cooldown.
        delay.filter(|_| deadline.is_some())
    }
}

impl Drop for RequestSlot<'_> {
    fn drop(&mut self) {
        // Leave the gap after the response body, even if an in-flight request is cancelled.
        *self.0 = (*self.0).max(Some(Instant::now() + REQUEST_GAP));
    }
}

fn retry_after_delay(header: Option<&HeaderValue>, now: Timestamp) -> Option<Duration> {
    let value = header?.to_str().ok()?.trim();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    let date = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
    if date <= now {
        return Some(Duration::ZERO);
    }
    date.duration_since(now).try_into().ok()
}

/// The unauthenticated Advent of Code HTTP client. A session is provided per private request.
#[derive(Clone)]
pub(crate) struct Aoc {
    client: Client,
}

/// A locally validated session cookie. It may have expired since it was saved.
#[derive(Clone)]
pub(crate) struct Session(Arc<SessionInner>);

struct SessionInner {
    cookie: HeaderValue,
    cache_scope: String,
}

impl Session {
    /// Accept a cookie value or a pasted `session=VALUE`, without making a network request.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        let value = raw.strip_prefix(COOKIE_PREFIX).unwrap_or(raw);
        ensure!(
            value.len() == SESSION_HEX_LEN && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Enter the 128-character hexadecimal value of the Advent of Code session cookie"
        );
        let mut cookie = HeaderValue::from_str(&format!("{COOKIE_PREFIX}{value}"))?;
        cookie.set_sensitive(true);
        Ok(Self(Arc::new(SessionInner {
            cookie,
            cache_scope: hex::encode(Sha256::digest(value.as_bytes())),
        })))
    }

    /// The raw value, for saving to Keychain only.
    pub(crate) fn secret(&self) -> &str {
        let cookie = self.0.cookie.as_bytes();
        str::from_utf8(&cookie[COOKIE_PREFIX.len()..]).expect("validated session is ASCII hex")
    }

    /// Opaque namespace for cached data that depends on the session.
    pub(crate) fn cache_scope(&self) -> &str {
        &self.0.cache_scope
    }
}

/// Parts completed by the signed-in user for one puzzle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Stars {
    #[default]
    None,
    One,
    Two,
}

/// An unlocked day and the signed-in user's progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CalendarDay {
    pub(crate) day: u8,
    pub(crate) stars: Stars,
}

/// The parts of a puzzle made available to this session.
#[derive(Serialize, Deserialize)]
pub(crate) struct Puzzle {
    pub(crate) title: String,
    pub(crate) html: String,
    pub(crate) parts: usize,
}

/// Advent of Code's reply to one answer submission.
#[derive(Debug)]
pub(crate) struct SubmissionReply {
    pub(crate) kind: SubmissionKind,
    pub(crate) message: String,
    pub(crate) retry_after: Option<Duration>,
}

/// What the reply confirmed about the attempted submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmissionKind {
    Accepted,
    Incorrect,
    Cooldown,
    Unavailable,
    Unknown,
}

impl Aoc {
    pub(crate) fn new() -> Result<Self> {
        // Keep reqwest 0.12's ring provider and bundled WebPKI roots.
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let provider = rustls::crypto::ring::default_provider();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .context("Unable to configure Advent of Code TLS")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];

        let client = Client::builder()
            .tls_backend_preconfigured(tls)
            .user_agent(USER_AGENT)
            .https_only(true)
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("Unable to initialize the Advent of Code connection")?;
        Ok(Self { client })
    }

    pub(crate) async fn authenticate(&self, raw: &str) -> Result<Session> {
        let session = Session::parse(raw)?;
        // A signed-out request to /settings redirects to the current event instead of returning 200.
        self.get("/settings", Some(&session), HTML).await?;
        Ok(session)
    }

    pub(crate) async fn events(&self) -> Result<Vec<u16>> {
        let html = self.get("/events", None, HTML).await?;
        parse_events(&html)
    }

    pub(crate) async fn days(&self, session: &Session, year: u16) -> Result<Vec<CalendarDay>> {
        let html = self.get(&format!("/{year}"), Some(session), HTML).await?;
        parse_days(&html, year)
    }

    pub(crate) async fn puzzle(&self, session: &Session, year: u16, day: u8) -> Result<Puzzle> {
        let path = format!("/{year}/day/{day}");
        let html = self.get(&path, Some(session), HTML).await?;
        parse_puzzle(&html, &site_url(&path)?)
    }

    pub(crate) async fn input(&self, session: &Session, year: u16, day: u8) -> Result<String> {
        let path = format!("/{year}/day/{day}/input");
        let text = self.get(&path, Some(session), PLAIN_TEXT).await?;
        parse_input(text)
    }

    /// Fetch the current puzzle page without consulting the description cache.
    pub(crate) async fn submission_part(
        &self,
        session: &Session,
        day: Day,
    ) -> Result<Option<Part>> {
        let path = format!("/{}/day/{}", day.year, day.day);
        let puzzle = site_url(&path)?;
        let answer = site_url(&format!("{path}/answer"))?;
        let html = self.get(&path, Some(session), HTML).await?;
        parse_submission_part(&html, &puzzle, &answer)
    }

    /// Send one reviewed answer after the caller has verified the currently open part.
    pub(crate) async fn post_answer(
        &self,
        session: &Session,
        day: Day,
        part: Part,
        answer: &str,
    ) -> Result<SubmissionReply> {
        let mut endpoint = site_url(&format!("/{}/day/{}/answer", day.year, day.day))?;
        let level = match part {
            Part::One => "1",
            Part::Two => "2",
        };
        endpoint
            .query_pairs_mut()
            .append_pair("level", level)
            .append_pair("answer", answer);
        // Use the URL form serializer, but keep the answer out of the request URL.
        let body = endpoint.query().unwrap_or_default().to_owned();
        endpoint.set_query(None);
        let request = self
            .client
            .post(endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body);

        let mut slot = RequestSlot::acquire(&NEXT_REQUEST_AT).await;
        let (response, retry_after) = send(request, Some(session), &mut slot).await?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            return Ok(SubmissionReply {
                kind: SubmissionKind::Cooldown,
                message:
                    "Advent of Code is rate limiting submissions. Wait before submitting again."
                        .to_owned(),
                retry_after,
            });
        }
        let html = response_text(response, Some(session), HTML).await?;
        parse_submission_reply(&html)
    }

    async fn get(&self, path: &str, session: Option<&Session>, media_type: &str) -> Result<String> {
        let request = self.client.get(site_url(path)?);
        let mut slot = RequestSlot::acquire(&NEXT_REQUEST_AT).await;
        let (response, _) = send(request, session, &mut slot).await?;
        response_text(response, session, media_type).await
    }
}

async fn send(
    mut request: RequestBuilder,
    session: Option<&Session>,
    slot: &mut RequestSlot<'_>,
) -> Result<(Response, Option<Duration>)> {
    if let Some(session) = session {
        request = request.header(COOKIE, session.0.cookie.clone());
    }
    let response = request
        .send()
        .await
        .context("Unable to reach Advent of Code")?;
    let retry_after = if response.status() == StatusCode::TOO_MANY_REQUESTS {
        slot.observe_rate_limit(response.headers().get(RETRY_AFTER), Timestamp::now())
    } else {
        None
    };
    Ok((response, retry_after))
}

async fn response_text(
    response: Response,
    session: Option<&Session>,
    media_type: &str,
) -> Result<String> {
    let status = response.status();
    if session.is_some()
        && (status.is_redirection()
            || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
            || (media_type == PLAIN_TEXT && status == StatusCode::BAD_REQUEST))
    {
        bail!("{SIGN_IN_AGAIN}")
    }
    ensure!(
        status == StatusCode::OK,
        "Advent of Code returned HTTP {}",
        status.as_u16()
    );
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(media_type)),
        "Advent of Code returned an unexpected response type"
    );
    let body = response
        .bytes()
        .await
        .context("Unable to read the Advent of Code response")?;
    String::from_utf8(body.into())
        .map_err(|error| error.utf8_error())
        .context("The Advent of Code response was not UTF-8")
}

fn site_url(path: &str) -> Result<Url> {
    let mut url = Url::parse(ORIGIN).context("Invalid Advent of Code origin")?;
    url.set_path(path);
    Ok(url)
}

fn selector(css: &str) -> Result<Selector> {
    Selector::parse(css)
        .map_err(|error| anyhow!("Invalid built-in CSS selector {css:?}: {error:?}"))
}

fn parse_events(html: &str) -> Result<Vec<u16>> {
    let document = Html::parse_document(html);
    let mut years: Vec<u16> = document
        .select(&selector("main .eventlist-event > a[href]")?)
        .filter_map(|link| {
            let href = link.value().attr("href")?.strip_prefix('/')?;
            if href.is_empty() {
                // The archive uses / for the latest event; its link text carries the year.
                let text: String = link.text().collect();
                parse_year(text.trim().strip_prefix('[')?.strip_suffix(']')?)
            } else {
                parse_year(href)
            }
        })
        .collect();
    ensure!(
        !years.is_empty(),
        "No Advent of Code events found in the archive"
    );
    years.sort_unstable_by(|a, b| b.cmp(a));
    years.dedup();
    Ok(years)
}

fn parse_year(value: &str) -> Option<u16> {
    if value.len() != 4 {
        return None;
    }
    value.parse().ok().filter(|year| *year >= FIRST_EVENT)
}

fn require_signed_in(document: &Html) -> Result<()> {
    ensure!(
        document
            .select(&selector(r#"header a[href$="/auth/login"]"#)?)
            .next()
            .is_none(),
        "{SIGN_IN_AGAIN}"
    );
    Ok(())
}

fn parse_submission_part(html: &str, puzzle: &Url, endpoint: &Url) -> Result<Option<Part>> {
    let document = Html::parse_document(html);
    require_signed_in(&document)?;
    ensure!(
        document
            .select(&selector(r#"header a[href$="/auth/logout"]"#)?)
            .next()
            .is_some(),
        "{SIGN_IN_AGAIN}"
    );

    let forms = selector("main form")?;
    let mut forms = document.select(&forms);
    let Some(form) = forms.next() else {
        return Ok(None);
    };
    if forms.next().is_some()
        || document.select(&selector("base[href]")?).next().is_some()
        || !form
            .value()
            .attr("method")
            .is_some_and(|method| method.eq_ignore_ascii_case("post"))
        || !form
            .value()
            .attr("action")
            .and_then(|action| puzzle.join(action).ok())
            .is_some_and(|action| action == *endpoint)
    {
        return Ok(None);
    }

    // Authorize only the standard controls, with no alternate field ownership or submit target.
    if document.select(&selector("[form]")?).next().is_some()
        || form
            .select(&selector("[formaction], [formmethod]")?)
            .next()
            .is_some()
    {
        return Ok(None);
    }
    let Some(answer) = submission_control(form, "answer")? else {
        return Ok(None);
    };
    if answer
        .value()
        .attr("type")
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("text"))
        || answer.value().attr("readonly").is_some()
    {
        return Ok(None);
    }
    let Some(level) = submission_control(form, "level")? else {
        return Ok(None);
    };
    if !level
        .value()
        .attr("type")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"))
    {
        return Ok(None);
    }
    Ok(match level.value().attr("value") {
        Some("1") => Some(Part::One),
        Some("2") => Some(Part::Two),
        _ => None,
    })
}

fn submission_control<'a>(form: ElementRef<'a>, name: &str) -> Result<Option<ElementRef<'a>>> {
    let controls = selector("[name]")?;
    let mut matches = form
        .select(&controls)
        .filter(|control| control.value().attr("name") == Some(name));
    let Some(control) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some()
        || control.value().name() != "input"
        || control.value().attr("disabled").is_some()
        || control
            .ancestors()
            .filter_map(ElementRef::wrap)
            .any(|ancestor| {
                let element = ancestor.value();
                element.attr("hidden").is_some()
                    || element.attr("inert").is_some()
                    || (element.name() == "fieldset" && element.attr("disabled").is_some())
            })
    {
        return Ok(None);
    }
    Ok(Some(control))
}

fn parse_submission_reply(html: &str) -> Result<SubmissionReply> {
    let document = Html::parse_document(html);
    require_signed_in(&document)?;
    let articles = selector("main article")?;
    let mut articles = document.select(&articles);
    let message = articles
        .next()
        .filter(|_| articles.next().is_none())
        .map(|article| {
            let mut text = String::new();
            for node in article.descendants() {
                match node.value() {
                    Node::Element(element) if matches!(element.name(), "p" | "div" | "br") => {
                        text.push(' ');
                    }
                    Node::Text(value)
                        if !node
                            .ancestors()
                            .filter_map(ElementRef::wrap)
                            .any(|ancestor| {
                                let element = ancestor.value();
                                matches!(element.name(), "script" | "style" | "template")
                                    || element.attr("hidden").is_some()
                            }) =>
                    {
                        text.push_str(value);
                    }
                    _ => {}
                }
            }
            let mut message = String::new();
            for word in text.split_whitespace() {
                if !message.is_empty() {
                    message.push(' ');
                }
                message.push_str(word);
            }
            message
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| {
            "Advent of Code did not return a recognizable submission reply.".to_owned()
        });

    let kind = if message.starts_with("That's the right answer!") {
        SubmissionKind::Accepted
    } else if message.starts_with("That's not the right answer") {
        SubmissionKind::Incorrect
    } else if message.starts_with("You gave an answer too recently") {
        SubmissionKind::Cooldown
    } else if message.starts_with("You don't seem to be solving the right level")
        || message.starts_with("Did you already complete it?")
        || message.starts_with("You've already completed")
    {
        SubmissionKind::Unavailable
    } else {
        SubmissionKind::Unknown
    };
    let retry_after = match kind {
        SubmissionKind::Incorrect | SubmissionKind::Cooldown => cooldown_duration(&message),
        _ => None,
    };
    Ok(SubmissionReply {
        kind,
        message,
        retry_after,
    })
}

fn cooldown_duration(message: &str) -> Option<Duration> {
    if let Some((before, _)) = message.split_once(" left to wait")
        && let Some((_, span)) = before
            .rsplit_once("You have ")
            .or_else(|| before.rsplit_once("you have "))
    {
        return parse_wait_span(span);
    }
    let (_, warning) = message.split_once("Please wait ")?;
    let (span, _) = warning.split_once(" before trying again")?;
    parse_wait_span(span)
}

fn parse_wait_span(mut remaining: &str) -> Option<Duration> {
    let mut seconds = 0u64;
    loop {
        remaining = remaining.trim_start();
        let (amount, unit) = if let Some(unit) = remaining.strip_prefix("one ") {
            (1, unit.trim_start())
        } else {
            let number = remaining.find(|ch: char| !ch.is_ascii_digit())?;
            let amount: u64 = remaining[..number].parse().ok()?;
            (amount, remaining[number..].trim_start())
        };
        let end = unit
            .find(|ch: char| !ch.is_ascii_alphabetic())
            .unwrap_or(unit.len());
        let scale = match &unit[..end] {
            "h" | "hour" | "hours" => 3600,
            "m" | "minute" | "minutes" => 60,
            "s" | "second" | "seconds" => 1,
            _ => return None,
        };
        seconds = seconds.checked_add(amount.checked_mul(scale)?)?;
        remaining = unit[end..].trim_start();
        if remaining.is_empty() {
            return Some(Duration::from_secs(seconds));
        }
        remaining = remaining.strip_prefix("and ").unwrap_or(remaining);
    }
}

fn parse_days(html: &str, year: u16) -> Result<Vec<CalendarDay>> {
    let document = Html::parse_document(html);
    require_signed_in(&document)?;
    let calendar_selector = selector("main .calendar")?;
    let calendar = document
        .select(&calendar_selector)
        .next()
        .context("Advent of Code did not return a calendar")?;
    let path = format!("/{year}/day/");
    let mut days: Vec<_> = calendar
        .select(&selector("a[href]:not([aria-disabled=true])")?)
        .filter_map(|link| {
            let href = link.value().attr("href")?;
            let day = href
                .strip_prefix(ORIGIN)
                .unwrap_or(href)
                .strip_prefix(&path)?;
            if day.is_empty() || !day.bytes().all(|digit| digit.is_ascii_digit()) {
                return None;
            }
            let day = day.parse().ok().filter(|day| DAYS.contains(day))?;
            let stars = link
                .value()
                .attr("class")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .filter_map(|class| match class {
                    "calendar-complete" => Some(Stars::One),
                    "calendar-verycomplete" => Some(Stars::Two),
                    _ => None,
                })
                .max()
                .unwrap_or_default();
            Some(CalendarDay { day, stars })
        })
        .collect();
    days.sort_unstable_by_key(|entry| (entry.day, std::cmp::Reverse(entry.stars)));
    days.dedup_by_key(|entry| entry.day);
    Ok(days)
}

fn parse_puzzle(html: &str, base: &Url) -> Result<Puzzle> {
    let mut document = Html::parse_document(html);
    require_signed_in(&document)?;

    // Rewrite the DOM rather than replacing source strings: attributes are decoded by the parser
    // and serialized safely, and text inside examples is left alone.
    let links: Vec<_> = document
        .select(&selector("main article.day-desc a[href]")?)
        .map(|link| link.id())
        .collect();
    for id in links {
        if let Some(mut node) = document.tree.get_mut(id)
            && let Node::Element(element) = node.value()
        {
            element.attrs.retain_mut(|(name, value)| {
                if &*name.local != "href" {
                    return true;
                }
                let Ok(url) = base.join(value) else {
                    return false;
                };
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return false;
                }
                *value = url.as_str().into();
                true
            });
        }
    }

    let articles = selector("main article.day-desc")?;
    let mut articles = document.select(&articles);
    let first = articles.next().context("No puzzle description found")?;
    let heading = first
        .select(&selector("h2")?)
        .next()
        .context("No puzzle title found")?;
    let heading: String = heading.text().collect();
    let heading = heading.trim();
    let title = heading
        .strip_prefix("--- Day ")
        .and_then(|heading| heading.split_once(": "))
        .and_then(|(_, title)| title.strip_suffix(" ---"))
        .unwrap_or(heading);
    ensure!(!title.is_empty(), "No puzzle title found");

    let mut html = first.inner_html();
    let mut parts = 0;
    for article in std::iter::once(first).chain(articles) {
        if parts > 0 {
            html.push('\n');
            html.push_str(&article.inner_html());
        }
        if let Some(answer) = accepted_answer(article) {
            let _ = write!(
                html,
                "\n<p class=\"{ANSWER_CLASS}\">Your puzzle answer was <code>"
            );
            html.push_str(&answer.inner_html());
            html.push_str("</code>.</p>");
        }
        parts += 1;
    }
    Ok(Puzzle {
        title: title.to_owned(),
        html,
        parts,
    })
}

fn accepted_answer(article: ElementRef<'_>) -> Option<ElementRef<'_>> {
    let sibling = article
        .next_siblings()
        .find(|node| !matches!(node.value(), Node::Text(text) if text.trim().is_empty()))?;
    let paragraph = ElementRef::wrap(sibling)?;
    if paragraph.value().name() != "p" {
        return None;
    }

    let mut children = paragraph.children();
    let prefix = children.next()?.value().as_text()?;
    let code = ElementRef::wrap(children.next()?)?;
    let suffix = children.next()?.value().as_text()?;
    (prefix.trim() == "Your puzzle answer was"
        && code.value().name() == "code"
        && code.first_child().is_some()
        && code.children().all(|node| node.value().is_text())
        && suffix.trim() == "."
        && children.next().is_none())
    .then_some(code)
}

fn parse_input(text: String) -> Result<String> {
    let start = text.trim_start_matches('\u{feff}').trim_start();
    ensure!(
        !start.is_empty(),
        "Advent of Code returned an empty puzzle input"
    );
    ensure!(
        !start.starts_with("Puzzle inputs differ by user") && !start.starts_with("Please log in"),
        "{SIGN_IN_AGAIN}"
    );
    let starts_with = |prefix: &str| {
        start
            .get(..prefix.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(prefix))
    };
    ensure!(
        !["<!doctype", "<html", "<head", "<body", "<main", "<form"]
            .into_iter()
            .any(starts_with),
        "Advent of Code returned HTML instead of puzzle input"
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_deadline_preserves_the_request_gap_and_usable_retry_after() {
        let wall_time = "1994-11-06T08:49:37Z".parse().unwrap();
        let cases = [
            (Some("60"), Some(60), 60),
            (Some("Sun, 06 Nov 1994 08:50:37 GMT"), Some(60), 60),
            (Some("1"), Some(1), 1),
            (Some("Sun, 06 Nov 1994 08:49:36 GMT"), Some(0), 0),
            (None, None, 180),
            (Some("not a date"), None, 180),
            (Some("18446744073709551615"), None, 180),
        ];
        for (header, expected_reply, expected_backoff) in cases {
            let gate = Mutex::new(None);
            let mut slot = RequestSlot(gate.try_lock().unwrap());
            let value = header.map(HeaderValue::from_static);
            let before_observe = Instant::now();
            let reply = slot.observe_rate_limit(value.as_ref(), wall_time);
            let after_observe = Instant::now();
            assert_eq!(reply, expected_reply.map(Duration::from_secs), "{header:?}");

            let before_drop = Instant::now();
            drop(slot);
            let after_drop = Instant::now();
            let deadline = (*gate.try_lock().unwrap()).unwrap();
            let backoff = Duration::from_secs(expected_backoff);
            let gap = Duration::from_secs(5);
            assert!(
                deadline >= (before_observe + backoff).max(before_drop + gap),
                "{header:?}"
            );
            assert!(
                deadline <= (after_observe + backoff).max(after_drop + gap),
                "{header:?}"
            );
        }
    }

    #[test]
    fn new_event_appears_at_midnight_est_and_stays_through_january() {
        for (now, latest) in [
            ("2026-12-01T04:59:59Z", 2025),
            ("2026-12-01T05:00:00Z", 2026),
            ("2027-01-01T12:00:00Z", 2026),
        ] {
            assert_eq!(latest_event_year(now.parse().unwrap()), latest);
        }
    }

    #[test]
    fn accepts_pasted_cookie_and_scopes_by_exact_value() {
        let value = "ab".repeat(64);
        let raw = Session::parse(&value).unwrap();
        let pasted = Session::parse(&format!("\n session={value}\r\n")).unwrap();
        let other = Session::parse(&"ba".repeat(64)).unwrap();
        assert_eq!(pasted.secret(), value);
        assert_eq!(raw.cache_scope(), pasted.cache_scope());
        assert_eq!(
            raw.cache_scope(),
            "31a4d733c8bc88da3d5d77e5645b7d20c3c4e30825438820c4df72d7eda8e469"
        );
        assert_ne!(raw.cache_scope(), other.cache_scope());
        assert!(Session::parse(&format!("{value}; user=1")).is_err());
        assert!(Session::parse(&format!("g{}", &value[1..])).is_err());
        assert!(Session::parse(&value[..127]).is_err());
    }

    #[test]
    fn invalid_built_in_selector_returns_an_error() {
        assert!(selector("[").is_err());
    }

    #[test]
    fn archive_includes_current_year_without_a_year_in_its_href() {
        let html = r#"<main>
            <a href="/2099">not an archive entry</a>
            <div class="eventlist-event"><a href="/2024">[2024]</a></div>
            <div class="eventlist-event"><a href="/">[2026]</a></div>
            <div class="eventlist-event"><a href="/2025">[2025]</a></div>
            <div class="eventlist-event"><a href="/2024">[2024]</a></div>
            <div class="eventlist-event"><a href="/help">[2099]</a></div>
        </main>"#;
        assert_eq!(parse_events(html).unwrap(), [2026, 2025, 2024]);
    }

    #[test]
    fn calendar_sorts_unlocked_days_and_keeps_their_completion_for_the_requested_year() {
        let html = r#"<main>
            <a href="/2026/day/7">unrelated</a>
            <pre class="calendar">
                <a class="calendar-verycomplete" href="/2026/day/3">3</a>
                <a href="/2026/day/2">2<span class="calendar-mark-complete">*</span></a>
                <span data-href="/2026/day/4" class="calendar-day4">4</span>
                <a class="calendar-complete" href="https://adventofcode.com/2026/day/1">1</a>
                <a href="/2026/day/1">duplicate</a>
                <a href="/2026/day/5" aria-disabled="true">disabled</a>
                <a href="/2025/day/8">wrong year</a>
                <a href="/2026/day/26">not a puzzle day</a>
                <a href="https://other.invalid/2026/day/6">wrong origin</a>
            </pre>
        </main>"#;
        assert_eq!(
            parse_days(html, 2026).unwrap(),
            [
                CalendarDay {
                    day: 1,
                    stars: Stars::One,
                },
                CalendarDay {
                    day: 2,
                    stars: Stars::None,
                },
                CalendarDay {
                    day: 3,
                    stars: Stars::Two,
                },
            ]
        );
        let locked = r#"<main><pre class="calendar"><span>1</span></pre></main>"#;
        assert!(parse_days(locked, 2026).unwrap().is_empty());
    }

    #[test]
    fn signed_out_calendar_is_not_mistaken_for_uncompleted_days() {
        let html = r#"<header><a href="/2026/auth/login">sign in</a></header>
            <main><pre class="calendar"><a href="/2026/day/1">1</a></pre></main>"#;
        let error = parse_days(html, 2026).unwrap_err();
        assert_eq!(error.to_string(), SIGN_IN_AGAIN);
    }

    #[test]
    fn puzzle_keeps_part_order_example_whitespace_and_safe_links() {
        let html = r##"<main>
            <article class="day-desc"><h2>--- Day 1: A <em>Title</em> ---</h2>
                <pre><code>  a &lt;b&gt;

    c
</code></pre>
                <a href="../about?one=1&amp;two=2">about</a>
                <a href="#more">fragment</a>
                <a href="//example.invalid/">external</a>
                <a href="java&#x09;script:alert(1)">unsafe</a>
            </article>
            <form><p>not a description</p></form>
            <article class="day-desc"><h2 id="more">A second part</h2></article>
        </main>"##;
        let puzzle = parse_puzzle(html, &site_url("/2026/day/1").unwrap()).unwrap();
        assert_eq!(puzzle.title, "A Title");
        assert_eq!(puzzle.parts, 2);
        assert!(!puzzle.html.contains("not a description"));
        let fragment = Html::parse_fragment(&puzzle.html);
        let hrefs: Vec<_> = fragment
            .select(&selector("a").unwrap())
            .map(|link| link.value().attr("href"))
            .collect();
        assert_eq!(
            hrefs,
            [
                Some("https://adventofcode.com/2026/about?one=1&two=2"),
                Some("https://adventofcode.com/2026/day/1#more"),
                Some("https://example.invalid/"),
                None,
            ]
        );
        let code: String = fragment
            .select(&selector("pre code").unwrap())
            .next()
            .unwrap()
            .text()
            .collect();
        assert_eq!(code, "  a <b>\n\n    c\n");
    }

    #[test]
    fn puzzle_keeps_accepted_answers_after_their_parts_as_escaped_code() {
        let html = r#"<main>
            <article class="day-desc"><h2>Synthetic Part One</h2></article>

            <p>Your puzzle answer was <code>&lt;label&gt; &amp; &amp;lt;</code>.</p>
            <article class="day-desc"><h2>Synthetic Part Two</h2></article>
            <p>Your puzzle answer was <code>example-two</code>.</p>
            <p>Both parts are complete.</p>
        </main>"#;
        let puzzle = parse_puzzle(html, &site_url("/2000/day/1").unwrap()).unwrap();
        assert_eq!(puzzle.parts, 2);

        let fragment = Html::parse_fragment(&puzzle.html);
        let blocks: Vec<String> = fragment
            .select(&selector("h2, p").unwrap())
            .map(|block| block.text().collect())
            .collect();
        assert_eq!(
            blocks,
            [
                "Synthetic Part One",
                "Your puzzle answer was <label> & &lt;.",
                "Synthetic Part Two",
                "Your puzzle answer was example-two.",
            ]
        );
        let answers: Vec<String> = fragment
            .select(&selector(&format!("p.{ANSWER_CLASS} > code")).unwrap())
            .map(|code| code.text().collect())
            .collect();
        assert_eq!(answers, ["<label> & &lt;", "example-two"]);
    }

    #[test]
    fn puzzle_omits_pending_forms_and_paragraphs_without_an_adjacent_accepted_answer() {
        for following in [
            r#"<form method="post" action="answer"><p>Answer:
                <input name="answer" value="pending-draft">
                <input type="hidden" name="level" value="1"></p>
            </form><p>Your puzzle answer was <code>not adjacent</code>.</p>"#,
            "<p>Both parts are complete. Visit <code>example</code> for more.</p>",
            "<p>Your puzzle answer was <code>example</code>. Try again.</p>",
            "<p>Your puzzle answer was <code><em>not plain text</em></code>.</p>",
        ] {
            let html = format!(
                r#"<main><article class="day-desc"><h2>Pending part</h2></article>{following}</main>"#
            );
            let puzzle = parse_puzzle(&html, &site_url("/2000/day/1").unwrap()).unwrap();
            assert_eq!(puzzle.parts, 1);
            let fragment = Html::parse_fragment(&puzzle.html);
            assert!(
                fragment
                    .select(&selector("p, form, input").unwrap())
                    .next()
                    .is_none(),
                "cached unexpected content after the part: {following}"
            );
        }
    }

    #[test]
    fn signed_out_puzzle_is_not_mistaken_for_a_session_with_only_part_one() {
        let html = r#"<header><a href="/2026/auth/login">sign in</a></header>
            <main><article class="day-desc"><h2>Day 1</h2></article></main>"#;
        assert!(parse_puzzle(html, &site_url("/2026/day/1").unwrap()).is_err());
    }

    #[test]
    fn authorizes_only_one_signed_in_puzzle_submission_form() {
        let puzzle = site_url("/2000/day/1").unwrap();
        let endpoint = site_url("/2000/day/1/answer").unwrap();
        let signed_in = r#"<header><a href="/auth/logout">Log Out</a></header>"#;
        let parse = |form: &str| {
            parse_submission_part(
                &format!("{signed_in}<main>{form}</main>"),
                &puzzle,
                &endpoint,
            )
            .unwrap()
        };
        let one = r#"<form method="post" action="/2000/day/1/answer">
            <input name="answer" type="text"><input name="level" type="hidden" value="1"></form>"#;
        assert_eq!(parse(one), Some(Part::One));
        assert_eq!(
            parse(&one.replace("value=\"1\"", "value=\"2\"")),
            Some(Part::Two)
        );
        assert_eq!(parse("<p>Both parts complete</p>"), None);
        assert_eq!(parse(&format!("{one}{one}")), None);

        for (original, malformed) in [
            ("method=\"post\"", "method=\"get\""),
            ("/2000/day/1/answer", "/2000/day/2/answer"),
            ("/2000/day/1/answer", "//example.invalid/2000/day/1/answer"),
            ("/2000/day/1/answer", "/2000/day/1/answer?other=1"),
            ("name=\"answer\"", "name=\"answer\" disabled"),
            ("name=\"answer\"", "name=\"answer\" form=\"outside\""),
            ("type=\"text\"", "type=\"hidden\""),
            ("type=\"hidden\"", "type=\"text\""),
            ("value=\"1\"", "value=\"3\""),
            (
                "</form>",
                "<input name=\"level\" type=\"hidden\" value=\"2\"></form>",
            ),
        ] {
            assert_eq!(
                parse(&one.replace(original, malformed)),
                None,
                "{malformed}"
            );
        }
        assert!(parse_submission_part(&format!("<main>{one}</main>"), &puzzle, &endpoint).is_err());
    }

    #[test]
    fn classifies_submission_replies_without_mistaking_wrong_answers_for_cooldowns() {
        for (body, expected, delay) in [
            (
                "That's the <em>right</em> answer! &amp; onward.",
                SubmissionKind::Accepted,
                None,
            ),
            (
                "That's not the right answer. Please wait one minute before trying again.",
                SubmissionKind::Incorrect,
                Some(60),
            ),
            (
                "That's not the right answer. You have 2m 5s left to wait.",
                SubmissionKind::Incorrect,
                Some(125),
            ),
            (
                "You gave an answer too recently. You have 4m 59s left to wait.",
                SubmissionKind::Cooldown,
                Some(299),
            ),
            (
                "You gave an answer too recently; you have 1 minute and 2 seconds left to wait.",
                SubmissionKind::Cooldown,
                Some(62),
            ),
            (
                "You gave an answer too recently. You have a while left to wait.",
                SubmissionKind::Cooldown,
                None,
            ),
            (
                "You don't seem to be solving the right level. Did you already complete it?",
                SubmissionKind::Unavailable,
                None,
            ),
            (
                "Something changed. That's the right answer!",
                SubmissionKind::Unknown,
                None,
            ),
        ] {
            let html = format!("<main><article><p>{body}</p></article></main>");
            let reply = parse_submission_reply(&html).unwrap();
            assert_eq!(reply.kind, expected, "{body}");
            assert_eq!(reply.retry_after, delay.map(Duration::from_secs), "{body}");
        }
        let accepted = parse_submission_reply(
            "<main><article><p>That's the <em>right</em> answer! &amp; onward.</p></article></main>",
        )
        .unwrap();
        assert_eq!(accepted.message, "That's the right answer! & onward.");

        for html in [
            "<article>That's the right answer!</article>",
            "<main><article>That's the right answer!</article><article>Other</article></main>",
            "<main><article><script>That's the right answer!</script></article></main>",
        ] {
            assert_eq!(
                parse_submission_reply(html).unwrap().kind,
                SubmissionKind::Unknown
            );
        }
    }

    #[test]
    fn input_rejects_mislabeled_pages_but_accepts_angle_brackets_and_exact_whitespace() {
        for invalid in [
            "\u{feff}\n <!DOCTYPE HTML><html></html>",
            "\nPuzzle inputs differ by user.\n",
            " \n",
        ] {
            assert!(parse_input(invalid.to_owned()).is_err());
        }
        let input = "  <{x}>\r\n\r\n";
        assert_eq!(parse_input(input.to_owned()).unwrap(), input);
    }
}
