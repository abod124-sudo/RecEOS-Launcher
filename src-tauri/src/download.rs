use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};
use tauri::Emitter;
use tauri::Manager;

use crate::config::{self, Network};
use crate::game;
use crate::scraper::unescape_html;

/// Page that hosts the current client download links. The launcher fetches this
/// at runtime and resolves the Windows build zip, so it stays correct when the
/// build version is bumped on the site.
const DOWNLOAD_PAGE: &str = "https://recroom.baby/downloads/";

/// Browser-like User-Agent — the download site rejects requests without one.
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Identifier for the client build this launcher expects. Bump this whenever the
/// client on the download page changes in a way that requires a fresh install;
/// any client installed under a different build id is treated as outdated and
/// the user is prompted to re-download. (See `check_install` -> `clientOutdated`.)
pub const REQUIRED_CLIENT_BUILD: &str = "recroom-baby-2016";

/// SHA-256 of the zip [`REQUIRED_CLIENT_BUILD`] names, lowercase hex.
///
/// What gets extracted here is executable code, and the URL it comes from is
/// scraped off a web page — so TLS proves only that the page and the CDN were
/// reached, not that the bytes are the build this launcher was tested against.
/// A pin turns that into something checkable.
///
/// `None` disables the check, which is the state to avoid: set it whenever
/// `REQUIRED_CLIENT_BUILD` is bumped, by downloading the zip once and running
///
/// ```text
/// certutil -hashfile client.zip SHA256
/// ```
///
/// A mismatch aborts before extraction, so a wrong value here is a loud
/// failure rather than a silent one.
pub const EXPECTED_CLIENT_SHA256: Option<&str> = None;

/// Lowercase hex SHA-256 of a file, read in chunks so a multi-gigabyte zip is
/// never held in memory.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};

    let mut file = fs::File::open(path).map_err(|e| format!("Failed to open for hashing: {}", e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed to read while hashing: {}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect())
}

/// Lowercase hex SHA-256 of bytes already in memory.
pub fn sha256_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// Compare a computed digest against an expected one, case- and
/// `sha256:`-prefix-insensitively.
pub fn digest_matches(actual: &str, expected: &str) -> bool {
    let expected = expected
        .trim()
        .trim_start_matches("sha256:")
        .trim_start_matches("SHA256:");
    actual.eq_ignore_ascii_case(expected.trim())
}

/// Basename of the download artifacts for `network`.
///
/// The networks keep separate zips and separate resume state, so a paused
/// Radium download is not clobbered by starting a Vanilla one (and vice versa).
fn zip_stem(network: Network) -> &'static str {
    match network {
        Network::Radium => "client.zip",
        Network::Vanilla => "client-vanilla.zip",
        Network::Stella => "client-stella.zip",
        Network::RecEos => "client-receos.zip",
    }
}

/// The User-Agent `network`'s client download is fetched with. Stella's
/// Cloudflare turns away anything but its own launcher's.
pub(crate) fn download_user_agent(network: Network) -> &'static str {
    match network {
        Network::Stella => crate::stella::USER_AGENT,
        Network::RecEos => crate::receos::USER_AGENT,
        Network::Radium | Network::Vanilla => BROWSER_UA,
    }
}

/// What a partial download is matched to when it is resumed: the URL it came
/// from, or for Rec EOS the pinned archive hash. A host change can then resume
/// the same build, while a different build can never reuse old partial bytes.
fn resume_key(network: Network, download_url: &str) -> String {
    match network {
        Network::RecEos => format!("receos:{}", crate::receos::CLIENT_SHA256),
        _ => download_url.to_string(),
    }
}

/// Atomic flag used to signal cancellation of an in-progress download.
static DOWNLOAD_CANCELLED: AtomicBool = AtomicBool::new(false);

/// The error a cancelled download or extraction ends with. The frontend
/// matches it exactly, to tell a cancel apart from a failure.
pub(crate) const CANCELLED: &str = "Cancelled";

/// Atomic flag used to pause an in-progress download. Unlike cancellation, a
/// pause leaves the partial file (and its resume metadata) on disk so the
/// download can be continued later — either by clicking Resume, or by reopening
/// the launcher after it was closed mid-download.
static DOWNLOAD_PAUSED: AtomicBool = AtomicBool::new(false);

/// Guards against two downloads running concurrently (e.g. cancel + immediate
/// re-download), which would race on the same client.zip and client directory.
static DOWNLOAD_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// How long to wait for the client zip's response headers.
pub(crate) const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the download loop looks at the pause and cancel flags while it
/// waits for the next chunk.
const FLAG_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// A download that receives nothing for this long is given up on (and can be
/// resumed), rather than left holding the download guard forever.
pub(crate) const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Largest client zip this will write to disk.
///
/// The extraction is capped (see [`MAX_EXTRACTED_BYTES`]) but the download in
/// front of it was not: a server that sends no length, or a wrong one, and
/// then simply keeps sending — a Vanilla URL is whatever the user typed —
/// filled the disk before anything stopped it. The real client is a few
/// gigabytes, and a zip is never larger than what it expands to.
const MAX_DOWNLOAD_BYTES: u64 = MAX_EXTRACTED_BYTES;

/// Whether a resumed download is still the same file as the partial one.
///
/// Without an ETag to send as `If-Range`, the server answers a range request
/// for whatever file is at the URL now, and a rebuilt client there would be
/// spliced onto the old one's first half. Its size is the one fingerprint left
/// to compare: a different total is a different file. A total either side
/// doesn't know says nothing either way.
fn same_file_total(recorded: u64, now: Option<u64>) -> bool {
    match now {
        Some(now) if recorded > 0 => now == recorded,
        _ => true,
    }
}

/// An `Instant` far enough back that the first progress event is sent at once.
///
/// `Instant::now() - interval` panics if the clock is younger than `interval`,
/// and the release profile turns a panic into an abort.
pub(crate) fn emit_now_baseline(interval: std::time::Duration) -> std::time::Instant {
    let now = std::time::Instant::now();
    now.checked_sub(interval).unwrap_or(now)
}

/// Claim the client for one operation that reads or rewrites its files — a
/// download, a file check or a repair — so no two run at once. The error is
/// what to tell the user.
pub(crate) fn claim_client_task() -> Result<DownloadGuard, String> {
    if DOWNLOAD_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return Err("A download or a file check is already running.".into());
    }
    Ok(DownloadGuard)
}

/// Whether a download, file check or repair is running. The game is not
/// started under one: its files are being written, or read to be judged.
pub fn client_busy() -> bool {
    DOWNLOAD_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Clear a cancel left over from an earlier operation, at the start of a new one.
pub(crate) fn reset_cancel() {
    DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
}

/// Whether the user has asked the running operation to stop.
pub(crate) fn cancel_requested() -> bool {
    DOWNLOAD_CANCELLED.load(Ordering::SeqCst)
}

/// Whether the user has asked the running download to pause.
pub(crate) fn pause_requested() -> bool {
    DOWNLOAD_PAUSED.load(Ordering::SeqCst)
}

/// Clear a pause left over from an earlier download, at the start of a new one.
pub(crate) fn reset_pause() {
    DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
}

/// RAII guard that clears `DOWNLOAD_IN_PROGRESS` on every exit path.
pub(crate) struct DownloadGuard;
impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOAD_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Metadata persisted next to a partial download (`client.zip.part.meta`) so an
/// interrupted download can be validated and resumed later. Survives launcher
/// restarts alongside the `.part` file itself.
#[derive(Clone)]
struct PartMeta {
    url: String,
    etag: String,
    total: u64,
    /// Whether the server can continue this download from where it stopped.
    /// Stella's can't: it sends the client with no length and no byte ranges,
    /// so asking for the rest gets the whole file again from the start.
    resumable: bool,
    /// For a download fetched in pieces over several connections (see
    /// `parallel_download`): how far each piece got. The `.part` file is then
    /// the full size from the start, so its length says nothing about how much
    /// of it is there. Empty for one fetched in a single stream, whose length
    /// is exactly what was fetched.
    pieces: Vec<crate::parallel_download::Piece>,
}

/// Whether a response says its server answers byte ranges: a 206 is proof,
/// and `Accept-Ranges: bytes` is the server saying so.
fn accepts_ranges(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) -> bool {
    status == reqwest::StatusCode::PARTIAL_CONTENT
        || headers
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|unit| unit.trim().eq_ignore_ascii_case("bytes")))
}

/// Read the sidecar resume metadata, if present and well-formed.
fn read_part_meta(path: &Path) -> Option<PartMeta> {
    let txt = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&txt).ok()?;
    Some(PartMeta {
        url: v.get("url")?.as_str()?.to_string(),
        etag: v.get("etag").and_then(|e| e.as_str()).unwrap_or("").to_string(),
        total: v.get("total").and_then(|t| t.as_u64()).unwrap_or(0),
        // Written before this was recorded. A server that sent neither a
        // length nor an ETag (Stella's) is taken as one that can't: there is
        // nothing to check a continued file against, and its partials are the
        // ones left by a Pause from before Pause was hidden for it.
        resumable: v.get("resumable").and_then(|r| r.as_bool()).unwrap_or_else(|| {
            v.get("total").and_then(|t| t.as_u64()).unwrap_or(0) > 0
                || !v.get("etag").and_then(|e| e.as_str()).unwrap_or("").is_empty()
        }),
        pieces: v
            .get("pieces")
            .and_then(|p| p.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|p| {
                        let pos = p.get(0)?.as_u64()?;
                        let end = p.get(1)?.as_u64()?;
                        Some(crate::parallel_download::Piece { pos, end })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Persist the sidecar resume metadata (best-effort).
fn write_part_meta(path: &Path, meta: &PartMeta) {
    let mut v = json!({ "url": meta.url, "etag": meta.etag, "total": meta.total, "resumable": meta.resumable });
    if !meta.pieces.is_empty() {
        v["pieces"] = json!(meta.pieces.iter().map(|p| [p.pos, p.end]).collect::<Vec<_>>());
    }
    // Through a temporary file: a pieced download rewrites this every second,
    // and one cut off halfway (a closed launcher) would leave a file that
    // doesn't parse, and with it no record of the gigabytes already fetched.
    if let Ok(txt) = serde_json::to_string(&v) {
        let tmp = path.with_extension("meta.tmp");
        if fs::write(&tmp, txt).is_ok() && fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// Pull the true total size out of a `Content-Range: bytes start-end/total`
/// header (the `Content-Length` of a 206 response is only the remaining bytes).
pub(crate) fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let v = headers
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    v.rsplit('/').next()?.trim().parse::<u64>().ok()
}

/// The first byte a `Content-Range: bytes start-end/total` header says the
/// body begins at.
pub(crate) fn parse_content_range_start(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let v = headers
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let range = v.trim().strip_prefix("bytes")?.trim_start();
    range.split('-').next()?.trim().parse::<u64>().ok()
}

/// Resolve a possibly-relative link from the download page into an absolute URL.
///
/// The launcher executes what it downloads, so a plaintext `http://` link from
/// the page is upgraded to https rather than fetched in the clear. (The old
/// `starts_with("http")` test also treated any string merely beginning with
/// those four letters as an absolute URL.)
fn resolve_link(raw: &str) -> String {
    if raw.starts_with("https://") {
        raw.to_string()
    } else if let Some(rest) = raw.strip_prefix("http://") {
        format!("https://{}", rest)
    } else if let Some(stripped) = raw.strip_prefix("//") {
        format!("https://{}", stripped)
    } else if raw.starts_with('/') {
        format!("https://recroom.baby{}", raw)
    } else {
        format!("https://recroom.baby/downloads/{}", raw)
    }
}

/// Pull the `ETag` header (the CDN's content fingerprint for this exact file)
/// out of a response, if present.
pub(crate) fn extract_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// HEAD the given URL and return its `ETag`, without downloading the body.
/// Returns `None` on any failure (missing header, network error, method not
/// allowed, etc.) — this is a best-effort secondary signal, not a hard error.
async fn fetch_remote_etag(url: &str, user_agent: &str) -> Option<String> {
    let response = crate::server::http()
        .head(url)
        .timeout(std::time::Duration::from_secs(10))
        .header("User-Agent", user_agent)
        .send()
        .await
        .ok()?;
    // An error page's own ETag says nothing about the file.
    if !response.status().is_success() {
        return None;
    }
    extract_etag(response.headers())
}

/// Whether the Stella client installed from the zip with ETag `installed` is
/// an older build than the one now on the server.
///
/// An install with no ETag came from Stella's old download address, which sent
/// none; that address went away when the 2026-12-10 build came out, so it is
/// always older. Every install from the current address records one.
fn stella_client_outdated(installed: &str, latest: &str) -> bool {
    fn tag(etag: &str) -> &str {
        etag.trim().trim_start_matches("W/")
    }
    tag(installed) != tag(latest)
}

/// Fetch the raw HTML of the downloads page.
///
/// The status is checked first: an error page or a Cloudflare challenge has no
/// Windows card in it, and was reported as "could not determine the latest
/// client version" — true, but no help working out that the site was down.
async fn fetch_download_page_html() -> Result<String, String> {
    let response = crate::server::http()
        .get(DOWNLOAD_PAGE)
        .timeout(std::time::Duration::from_secs(20))
        .header("User-Agent", BROWSER_UA)
        .send()
        .await
        .map_err(|e| format!("Failed to load download page: {}", e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("The download page answered HTTP {}.", status.as_u16()));
    }
    crate::server::read_text_capped(response)
        .await
        .map_err(|e| format!("Failed to read download page: {}", e))
}

/// Extract the Windows build's version string and download link from the
/// downloads page's "Windows" card, e.g.
/// `<h3>Windows</h3><p>0.9.2</p><p><a href="...windows.zip">Download</a></p>`.
fn extract_windows_card(html: &str) -> Option<(String, String)> {
    // Compiled once: this runs on every update check, and building the pattern
    // costs more than matching it against the page.
    static RE: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    let re = RE
        .get_or_init(|| {
            regex::Regex::new(
                r#"(?s)<h3>\s*Windows\s*</h3>\s*<p>([^<]+)</p>\s*<p><a href="([^"]+)""#,
            )
            .ok()
        })
        .as_ref()?;
    let c = re.captures(html)?;
    Some((
        c.get(1)?.as_str().trim().to_string(),
        c.get(2)?.as_str().to_string(),
    ))
}

/// Extract patch notes (version, date, bullet list) from the downloads page,
/// newest first, as published on the site.
fn extract_patch_notes(html: &str) -> Vec<Value> {
    static BLOCK: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    static LI: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();

    let block_re = BLOCK.get_or_init(|| {
        regex::Regex::new(
            r#"(?s)<div class="well patch-note"><h3>([^<]+)</h3><p class="muted">([^<]+)</p><ul>(.*?)</ul></div>"#,
        )
        .ok()
    });
    let li_re = LI.get_or_init(|| regex::Regex::new(r#"(?s)<li>(.*?)</li>"#).ok());

    let (Some(block_re), Some(li_re)) = (block_re.as_ref(), li_re.as_ref()) else {
        return Vec::new();
    };

    block_re
        .captures_iter(html)
        .take(10)
        .map(|cap| {
            let version = cap[1].trim().to_string();
            let date = cap[2].trim().to_string();
            let notes: Vec<String> = li_re
                .captures_iter(&cap[3])
                .map(|m| unescape_html(m[1].trim()))
                .collect();
            json!({ "version": version, "date": date, "notes": notes })
        })
        .collect()
}

/// The numeric release of a version string, and its pre-release suffix.
///
/// `"v4.1.0-beta.2"` is `([4, 1, 0], "beta.2")`; `"4.1.0"` is `([4, 1, 0], "")`.
/// A leading `v` is dropped, `+build` metadata is discarded (semver says it
/// takes no part in ordering), everything after the first `-` is the
/// pre-release suffix, and each remaining dotted segment is read up to its
/// first non-digit.
///
/// Splitting the suffix off is what the old parse missed: it split on `.`
/// first, so `"4.1.0-beta"` became `["4", "1", "0-beta"]`, and `"0-beta"`
/// failed to parse and fell back to 0 — making a pre-release compare exactly
/// equal to the release it precedes. A `-beta` tag on GitHub was therefore
/// never offered to anyone on the final, and vice versa.
fn version_parts(s: &str) -> (Vec<u64>, &str) {
    let s = s.trim().trim_start_matches('v');
    let s = s.split('+').next().unwrap_or(s);
    let (release, pre) = match s.find('-') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    let nums = release
        .split('.')
        .map(|part| {
            let digits = part.trim();
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            digits[..end].parse::<u64>().unwrap_or(0)
        })
        .collect();
    (nums, pre)
}

/// Compare two dotted version strings (e.g. "0.9.2", "v3.5.2" or "v4.1.0-rc1"),
/// returning true if `a` is greater than `b`. A leading 'v' is stripped from
/// each side; non-numeric or missing segments are treated as 0.
///
/// A pre-release sorts *below* the release with the same numbers, as semver
/// says: `4.1.0-beta < 4.1.0`. Two pre-releases of the same version fall back
/// to comparing their suffixes as text, which orders the shapes actually used
/// (`alpha` < `beta` < `rc`, and `rc1` < `rc2`) correctly.
pub fn version_gt(a: &str, b: &str) -> bool {
    let (a_parts, a_pre) = version_parts(a);
    let (b_parts, b_pre) = version_parts(b);
    let max_len = a_parts.len().max(b_parts.len());

    for i in 0..max_len {
        let a_val = a_parts.get(i).copied().unwrap_or(0);
        let b_val = b_parts.get(i).copied().unwrap_or(0);
        if a_val > b_val {
            return true;
        }
        if a_val < b_val {
            return false;
        }
    }

    // Same numbers: only the pre-release suffix can separate them.
    match (a_pre.is_empty(), b_pre.is_empty()) {
        // A release beats a pre-release of the same version.
        (true, false) => true,
        (false, true) => false,
        (true, true) => false,
        (false, false) => a_pre > b_pre,
    }
}

/// Fetch the download page and resolve the version + direct URL of the
/// Windows client zip. Falls back to a generic `.zip` link (with an unknown
/// version) if the page layout doesn't match the expected "Windows" card.
async fn resolve_download_info(
    app: &tauri::AppHandle,
    network: Network,
) -> Result<(String, String), String> {
    if network == Network::Stella {
        // A fixed "latest" URL with no version published beside it.
        return Ok((String::new(), crate::stella::CLIENT_URL.to_string()));
    }
    if network == Network::RecEos {
        // R2 serves an immutable archive directly; the zip is pinned by hash below.
        return Ok((crate::receos::CLIENT_VERSION.to_string(), crate::receos::CLIENT_URL.to_string()));
    }
    if network == Network::Vanilla {
        // Vanilla has no published build yet — vanillarec.net lists every
        // platform as "coming soon" with dead download buttons — so the URL is
        // whatever the user configured in Settings. The UI does not offer a
        // Download action at all while this is blank.
        let cfg = config::current(app);
        let url = cfg.vanilla.client_url.trim().to_string();
        if url.is_empty() {
            return Err(
                "No Vanilla client URL is configured. Vanilla has not published a \
                 download yet; set one in Settings once it does."
                    .into(),
            );
        }
        // Parsed rather than prefix-matched: `starts_with("https://")` alone
        // says nothing about where the bytes come from, and these bytes become
        // executables. There is no build to pin a hash against, so the host is
        // the only thing that can be checked — and a URL that isn't well-formed
        // at all should fail here rather than at fetch time.
        let parsed = reqwest::Url::parse(&url)
            .map_err(|_| "The Vanilla client URL is not a valid URL.".to_string())?;
        if parsed.scheme() != "https" {
            return Err("The Vanilla client URL must start with https://".into());
        }
        if parsed.host_str().unwrap_or("").is_empty() {
            return Err("The Vanilla client URL has no host.".into());
        }
        return Ok((String::new(), url));
    }

    // ─── TEMPORARY TEST OVERRIDE — REMOVE BEFORE RELEASE ───────────────────
    // The tenwholeyears download page was shut down, so hardcode a known-good
    // client zip on the recroomarchive CDN just so the download flow can be
    // tested end-to-end. Delete this block to restore normal page resolution.
    return Ok((
        "test".to_string(),
        "https://cdn.recroomarchive.org/radium/game-client/production/toukeh24kq6w2v4lndyc4z0pblvfyj75/windows/client.zip".to_string(),
    ));
    // ───────────────────────────────────────────────────────────────────────

    #[allow(unreachable_code)]
    let html = fetch_download_page_html().await?;

    if let Some((version, raw_url)) = extract_windows_card(&html) {
        return Ok((version, resolve_link(&raw_url)));
    }

    // Fallback: any .zip link on the page, version unknown.
    let win_re = regex::Regex::new(r#"href\s*=\s*["']([^"']*windows[^"']*\.zip)["']"#)
        .map_err(|e| e.to_string())?;
    if let Some(c) = win_re.captures(&html) {
        return Ok((String::new(), resolve_link(c.get(1).unwrap().as_str())));
    }
    let zip_re = regex::Regex::new(r#"href\s*=\s*["']([^"']*\.zip)["']"#)
        .map_err(|e| e.to_string())?;
    if let Some(c) = zip_re.captures(&html) {
        return Ok((String::new(), resolve_link(c.get(1).unwrap().as_str())));
    }

    Err("Could not find a Windows download link on the download page.".into())
}

/// Check recroom.baby for a newer client build than the one currently
/// installed, returning version info and "what's new" patch notes for a
/// Steam-style update prompt.
#[tauri::command]
pub async fn check_client_update(app: tauri::AppHandle, network: Option<String>) -> Value {
    let cfg = config::current(&app);
    let network = Network::parse(network.as_deref());

    // Vanilla's CDN manifest carries the current game version.
    if network == Network::Vanilla {
        if !crate::vanilla_game::game_installed() {
            return json!({ "success": true, "hasUpdate": false });
        }
        return crate::vanilla_game::check_update().await;
    }

    if cfg.game_exe_for(network).is_empty() {
        return json!({ "success": true, "hasUpdate": false });
    }

    // Stella publishes no version number, but its zip has an ETag, recorded
    // when it was installed: a different one is a different build. (Stella's
    // patch, which changes far more often, has its own check:
    // `stella_patch_status`.)
    if network == Network::Stella {
        let agent = download_user_agent(network);
        let Some(latest) = fetch_remote_etag(crate::stella::CLIENT_URL, agent).await else {
            return json!({ "success": false, "error": "Stella's download server didn't answer." });
        };
        return json!({
            "success": true,
            "hasUpdate": stella_client_outdated(cfg.client_etag_for(network), &latest),
            "versionKnown": false,
        });
    }

    // Update checking is driven by scraping the recroom.baby download page,
    // which describes Radium's client only. Rec EOS's client is one pinned
    // build; its mod has its own check.
    if network != Network::Radium {
        return json!({ "success": true, "hasUpdate": false, "versionKnown": false });
    }

    let html = match fetch_download_page_html().await {
        Ok(h) => h,
        Err(e) => return json!({ "success": false, "error": e }),
    };

    let (latest_version, download_url) = match extract_windows_card(&html) {
        Some((version, raw_url)) => (version, resolve_link(&raw_url)),
        None => {
            return json!({
                "success": false,
                "error": "Could not determine the latest client version."
            });
        }
    };

    let installed_version = cfg.client_version.clone();
    let version_known = !installed_version.is_empty();
    let version_is_newer = !latest_version.is_empty() && version_gt(&latest_version, &installed_version);

    // Version numbers alone can miss a silent rebuild of the same version, so
    // also compare the CDN's ETag (a real content fingerprint) against the one
    // captured at download time. This is the authoritative "did the file
    // actually change" check; the version string is just for display. Skip
    // the extra network round-trip when the version comparison alone already
    // proves an update exists.
    let etag_changed = if version_known && !version_is_newer {
        let remote_etag = fetch_remote_etag(&download_url, BROWSER_UA).await;
        !cfg.client_etag.is_empty()
            && remote_etag
                .as_deref()
                .map(|e| e != cfg.client_etag)
                .unwrap_or(false)
    } else {
        false
    };

    // Clients installed before live version tracking was added (or by an older
    // launcher build) have no recorded version, so a direct comparison is
    // impossible. Recommend a sync exactly once — persisted so this doesn't
    // re-fire as a false "update available" on every single future check.
    let has_update = if version_known {
        version_is_newer || etag_changed
    } else if cfg.client_build == REQUIRED_CLIENT_BUILD
        && !latest_version.is_empty()
        && !cfg.client_version_sync_prompted
    {
        // Re-read rather than writing back the `cfg` captured at the top of
        // this function. Two awaits have happened since — the download page
        // fetch, and sometimes a HEAD for the ETag — which is seconds during
        // which the settings UI can have saved a change the user just made.
        // Saving the stale copy over it reverted that change silently. Only
        // this one flag belongs to this function.
        let _ = config::update(&app, |cfg| cfg.client_version_sync_prompted = true);
        true
    } else {
        false
    };

    let patch_notes: Vec<Value> = if has_update {
        extract_patch_notes(&html)
            .into_iter()
            .filter(|n| {
                n.get("version")
                    .and_then(|v| v.as_str())
                    .map(|v| !version_known || v == latest_version || version_gt(v, &installed_version))
                    .unwrap_or(false)
            })
            .collect()
    } else {
        Vec::new()
    };

    json!({
        "success": true,
        "hasUpdate": has_update,
        "versionKnown": version_known,
        "sameVersionRebuilt": version_known && !version_is_newer && etag_changed,
        "installedVersion": installed_version,
        "latestVersion": latest_version,
        "downloadUrl": download_url,
        "patchNotes": patch_notes
    })
}

// ─── Download + extract client ──────────────────────────────────────────────

/// Download the game client zip from the CDN and extract it to the client
/// directory.
///
/// Emits `download-progress` events to the frontend during both the download
/// and extraction phases. Returns `{ success: true, exePath }` on success.
#[tauri::command]
pub async fn download_client(
    app: tauri::AppHandle,
    network: Option<String>,
) -> Result<Value, String> {
    // Vanilla's game is a file list on Vanilla's CDN, not a zip: its own
    // downloader, which also has Vanilla's launcher sign the install off.
    if Network::parse(network.as_deref()) == Network::Vanilla {
        return Ok(match crate::vanilla_game::download(app).await {
            Ok(val) => val,
            Err(err) => json!({ "success": false, "error": err }),
        });
    }
    match download_client_impl(app, Network::parse(network.as_deref()), None).await {
        Ok(val) => Ok(val),
        Err(err) => Ok(json!({ "success": false, "error": err })),
    }
}

/// Download `network`'s client zip again, then take from it only the
/// `damaged` files a file check found, rather than reinstalling. For a server
/// that can't send single files (see the `verify` module).
pub(crate) async fn download_and_repair(
    app: tauri::AppHandle,
    network: Network,
    damaged: Vec<crate::verify::FileRecord>,
) -> Result<Value, String> {
    download_client_impl(app, network, Some(damaged)).await
}

/// The client zip's URL for `network`, as a download would fetch it.
pub(crate) async fn resolve_client_url(app: &tauri::AppHandle, network: Network) -> Result<String, String> {
    let (_, url) = resolve_download_info(app, network).await?;
    if !url.starts_with("https://") {
        return Err("Refusing to download the client over an insecure URL.".into());
    }
    Ok(url)
}

/// Files removed when dropped, whichever way the function holding it ends.
struct RemoveOnDrop(Vec<std::path::PathBuf>);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// A download and install, or with `repair` a download that replaces only
/// those files (see [`download_and_repair`]).
async fn download_client_impl(
    app: tauri::AppHandle,
    network: Network,
    repair: Option<Vec<crate::verify::FileRecord>>,
) -> Result<Value, String> {
    // Reject a second concurrent download — a cancelled download keeps running
    // until its next chunk, so a quick re-click could otherwise start a second
    // writer on the same client.zip.
    if DOWNLOAD_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return Err("A download is already in progress.".into());
    }
    let _guard = DownloadGuard;

    // Block if the game is already running.
    if game::game_running(&app) {
        return Err("Cannot download or install while the game is running.".into());
    }

    // Reset cancellation/pause flags — this call either starts a fresh download
    // or resumes a paused/interrupted one, so both must be cleared.
    DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
    DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);

    let cfg = config::current(&app);
    let client_dir = config::get_client_dir_for(&app, &cfg, network);
    let user_data = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    crate::linux::guard_client_cleanup(&app, Path::new(&client_dir))?;

    // Ensure directories exist.
    fs::create_dir_all(&user_data).map_err(|e| e.to_string())?;
    fs::create_dir_all(&client_dir).map_err(|e| e.to_string())?;

    // A repair downloads under a name of its own, and never keeps what it
    // downloaded: the resume offered at startup installs, and a repair's
    // partial file picked up by it would reinstall over the client the repair
    // was meant to leave in place.
    let stem = match &repair {
        Some(_) => format!("repair-{}", zip_stem(network)),
        None => zip_stem(network).to_string(),
    };
    let client_zip = user_data.join(&stem);
    let part_path = user_data.join(format!("{}.part", stem));
    let meta_path = user_data.join(format!("{}.part.meta", stem));
    let _repair_leftovers = repair
        .as_ref()
        .map(|_| RemoveOnDrop(vec![client_zip.clone(), part_path.clone(), meta_path.clone()]));

    // A completed zip from a previous run is stale — remove it so we never
    // extract an old build. (In-progress resume state lives in the .part file.)
    if client_zip.exists() {
        let _ = fs::remove_file(&client_zip);
    }

    // ── Phase 1: Download ──────────────────────────────────────────────
    let _ = app.emit("download-progress", json!({
        "phase": "download",
        "pct": 0,
        "downloaded": 0,
        "total": 0,
        "speed": 0,
        "eta": -1
    }));

    // Resolve the current Windows client zip (and its version) from the download page.
    let (resolved_version, download_url) = resolve_download_info(&app, network).await?;

    // Belt and braces: whatever produced this URL — a scraped page, a
    // user-supplied Vanilla URL — the bytes become an executable, so they are
    // never fetched over a channel that can be rewritten in transit.
    if !download_url.starts_with("https://") {
        return Err("Refusing to download the client over an insecure URL.".into());
    }

    // Resume support: if a partial download for this exact URL already exists,
    // continue it with a byte-range request instead of starting over. The .part
    // file and its sidecar metadata survive launcher restarts, so this resumes a
    // download interrupted by a pause OR by closing the launcher entirely.
    let existing_meta = read_part_meta(&meta_path);
    let resume_key = resume_key(network, &download_url);
    let mut resume_from: u64 = 0;
    if part_path.exists() {
        if let Some(m) = &existing_meta {
            // Only a single-stream partial is measured by its length; a pieced
            // one is full size from the start (see `piece_resume`).
            if m.url == resume_key && m.pieces.is_empty() {
                resume_from = fs::metadata(&part_path).map(|md| md.len()).unwrap_or(0);
            }
        }
    }
    // A download fetched in pieces continues from its pieces' recorded
    // progress, provided they still describe this file and the file on disk.
    let piece_resume = existing_meta
        .as_ref()
        .filter(|m| {
            m.url == resume_key
                && m.resumable
                && !m.etag.is_empty()
                && crate::parallel_download::pieces_cover(&m.pieces, m.total)
                && fs::metadata(&part_path).map(|md| md.len()).ok() == Some(m.total)
        })
        .cloned();
    // A partial file we can't validate (missing/mismatched metadata) can't be
    // trusted — discard it and start clean.
    if resume_from == 0 && piece_resume.is_none() {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
    }

    // No overall `.timeout()`: that would cap the whole multi-gigabyte body.
    // Stalls are caught per read in the loop below instead. `https_only` also
    // covers redirects, which the `https://` check above cannot see — a CDN
    // bouncing to plain http would otherwise be followed.
    //
    // No transparent decompression either (the crate features switch it on for
    // every client by default). Byte ranges count the bytes on the wire, so a
    // resume offset taken from a decoded file would point into the middle of
    // the encoded one — and a zip gains nothing from being gzipped again.
    let http = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .build()
        .map_err(|e| e.to_string())?;

    let resolved_etag: Option<String> = if let Some(meta) = piece_resume {
        let etag = meta.etag.clone();
        run_pieces(&app, http.clone(), &download_url, network, &part_path, &meta_path, meta, false).await?;
        Some(etag)
    } else {
    let send = |from: u64| {
        let mut req = http.get(&download_url).header("User-Agent", download_user_agent(network));
        if from > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={}-", from));
            // If-Range: the server returns 206 (continue) only if the file still
            // matches this ETag, otherwise a full 200 — so we never stitch
            // together bytes from two different builds.
            if let Some(m) = &existing_meta {
                if !m.etag.is_empty() {
                    req = req.header(reqwest::header::IF_RANGE, m.etag.clone());
                }
            }
        }
        async move {
            tokio::time::timeout(RESPONSE_TIMEOUT, req.send())
                .await
                .map_err(|_| "The download server did not respond. Try again later.".to_string())?
                .map_err(|e| format!("Download request failed: {}", crate::net_error::describe(&e)))
        }
    };

    let mut response = send(resume_from).await?;

    // 416: the partial file is already as long as the file — or longer, if the
    // build was replaced by a smaller one. That happens when a pause lands
    // between the last chunk and the end of the stream. Retrying the same range
    // can only fail the same way, so the partial is dropped and the download
    // starts over rather than leaving Resume broken for good.
    //
    // A 206 for some other range than the one asked for is treated the same
    // way. Appending it would splice the wrong bytes into the middle of the
    // zip, which only a pinned hash would catch, and only once the whole
    // download is done; without one it is extracted over the old install.
    //
    // And so is a 206 for a file of a different size: see `same_file_total`.
    let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let wrong_range = partial && parse_content_range_start(response.headers()) != Some(resume_from);
    let changed_file = partial
        && !same_file_total(
            existing_meta.as_ref().map(|m| m.total).unwrap_or(0),
            parse_content_range_total(response.headers()),
        );
    if resume_from > 0
        && (response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE || wrong_range || changed_file)
    {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
        resume_from = 0;
        response = send(0).await?;
    }

    let status = response.status();
    if network == Network::Stella && status == reqwest::StatusCode::NOT_FOUND {
        // Stella's fixed "latest build" address answering 404 is Stella's
        // server having no build there, not anything on the player's side.
        return Err("Stella's server has no Windows build to download right now (HTTP 404). Check Stella's Discord for news, then try again later.".into());
    }
    if !status.is_success() {
        return Err(format!("HTTP error: {}", status));
    }

    // 206 Partial Content => our range was honored, append to the .part file.
    // Anything else (200) => the server sent the whole file, so start over.
    let is_resume = status == reqwest::StatusCode::PARTIAL_CONTENT && resume_from > 0;
    // A resume the server answered with the whole file: it starts again from
    // nothing, which the page says rather than letting the count drop to 0 KB.
    let restarted = resume_from > 0 && !is_resume;
    if !is_resume {
        resume_from = 0;
    }
    // Whether a pause, a dropped connection or a closed launcher can be picked
    // up from here later. When it can't, there is no Pause to offer, and no
    // partial file worth keeping: going on means starting over either way.
    let resumable = accepts_ranges(status, response.headers());

    // Capture the CDN's ETag for this build so future checks can detect a
    // rebuilt zip even if the version number on the download page is unchanged.
    let resolved_etag = extract_etag(response.headers());

    // For a 206 the Content-Length is only the *remaining* bytes, so derive the
    // true total from Content-Range; fall back to the stored total if needed.
    let total: u64 = if is_resume {
        parse_content_range_total(response.headers())
            .or_else(|| existing_meta.as_ref().map(|m| m.total).filter(|t| *t > 0))
            .unwrap_or(0)
    } else {
        response.content_length().unwrap_or(0)
    };

    // Refused before a byte is written when the server says so up front; the
    // loop below holds a server that doesn't to the same line.
    if total > MAX_DOWNLOAD_BYTES {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
        return Err(format!(
            "Refusing to download: the file is {}, over the {} limit.",
            human_bytes(total),
            human_bytes(MAX_DOWNLOAD_BYTES)
        ));
    }

    // Refused before a byte is written, too, when the drives haven't the room:
    // starting anyway only fails at once (a pieced download claims the whole
    // file up front) or partway through, with gigabytes fetched for nothing.
    // What the game takes once out of the zip is known only for a pinned
    // build, and only matters for a first install; an install replacing one
    // frees about as much as it writes, and is checked again before extracting.
    //
    // A partial this run continues is kept whatever the answer, so freeing
    // space and pressing the button again picks up where it stopped. One it
    // starts over from is truncated below anyway, so it goes first and its
    // bytes count as free.
    {
        if !is_resume {
            let _ = fs::remove_file(&part_path);
        }
        let download_left = total.saturating_sub(resume_from);
        let install = match network {
            Network::RecEos if repair.is_none() && game::find_game_exe_for(network, &client_dir).is_none() => {
                crate::receos::CLIENT_EXTRACTED_BYTES
            }
            _ => 0,
        };
        check_space(&space_needed(&user_data, download_left, Path::new(&client_dir), install))?;
    }

    // A big file from a server that answers byte ranges, with an ETag to hold
    // every piece to the same build, is fetched over several connections at
    // once: one stream from R2 runs at a few MB/s for a player far from it.
    // A single-stream partial the server agreed to continue (a 206) carries on
    // as it started.
    let go_pieces = !is_resume
        && resumable
        && resolved_etag.is_some()
        && total >= crate::parallel_download::MIN_PARALLEL_SIZE;
    if go_pieces {
        drop(response);
        let meta = PartMeta {
            url: resume_key.clone(),
            etag: resolved_etag.clone().unwrap_or_default(),
            total,
            resumable: true,
            pieces: crate::parallel_download::split(total),
        };
        // Full size up front: each piece is written to its own place in it,
        // and the disk space is claimed before gigabytes are fetched into it.
        fs::File::create(&part_path)
            .and_then(|f| f.set_len(total))
            .map_err(|e| write_error("the download", &user_data, &e))?;
        write_part_meta(&meta_path, &meta);
        run_pieces(&app, http.clone(), &download_url, network, &part_path, &meta_path, meta, restarted).await?;
    } else {
    // Persist resume metadata up front, so even a hard close on the very next
    // chunk leaves enough behind to continue from.
    write_part_meta(&meta_path, &PartMeta {
        url: resume_key.clone(),
        etag: resolved_etag.clone().unwrap_or_default(),
        total,
        resumable,
        pieces: Vec::new(),
    });
    // At once, so Pause goes before anyone can press it, and a restart is
    // explained before the count is seen starting from 0.
    let _ = app.emit("download-progress", json!({
        "phase": "download",
        "pct": if total > 0 { ((resume_from as f64 / total as f64) * 100.0).min(99.0) as i64 } else { -1 },
        "downloaded": resume_from,
        "total": total,
        "speed": 0,
        "eta": -1,
        "resumable": resumable,
        "restarted": restarted
    }));
    // What to do with the partial file when this run stops early: keep it to
    // continue from, or, when it can't be continued, remove it.
    let stop_early = |message_resumable: String, message_restart: &str| -> String {
        if resumable {
            message_resumable
        } else {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            message_restart.to_string()
        }
    };

    let mut downloaded: u64 = resume_from;
    let session_start_bytes = resume_from; // for a speed/ETA based on this run only
    let start_time = std::time::Instant::now();

    // Throttle progress events: chunks can arrive hundreds of times per second,
    // and each emit is an IPC round-trip to the webview.
    const EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
    let mut last_emit = emit_now_baseline(EMIT_INTERVAL);

    // Stream the response body to disk — append when resuming, otherwise create.
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let file = if is_resume {
        fs::OpenOptions::new()
            .append(true)
            .open(&part_path)
            .map_err(|e| format!("Failed to open partial file: {}", e))?
    } else {
        fs::File::create(&part_path)
            .map_err(|e| write_error("the download", &user_data, &e))?
    };
    // Chunks arrive a few kilobytes at a time, and each unbuffered write_all
    // was its own system call on the async worker — thousands of them per
    // gigabyte. Every early exit below drops this, which flushes it, and a
    // resume measures the .part on disk rather than trusting `downloaded`, so a
    // flush that fails on the way out costs nothing but a re-fetched tail.
    let mut file = std::io::BufWriter::with_capacity(1024 * 1024, file);

    let mut last_data = std::time::Instant::now();
    loop {
        // Waited on in short slices rather than outright. Pause and Cancel are
        // only flags, and a connection that goes quiet without closing never
        // hands back another chunk: waiting on `next()` alone left both buttons
        // dead and the download guard held until the launcher was restarted.
        let chunk_result = match tokio::time::timeout(FLAG_POLL_INTERVAL, stream.next()).await {
            Ok(Some(chunk)) => Some(chunk),
            Ok(None) => break,
            Err(_) => None,
        };

        // Cancellation wipes the partial file — the user wants to start fresh.
        if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            return Err(CANCELLED.into());
        }

        // A download that can't be continued can't be paused either: stopped,
        // it could only start again from nothing. The page offers no Pause for
        // one, and a press that reaches here anyway is let go, so the download
        // carries on rather than being thrown away.
        if !resumable && DOWNLOAD_PAUSED.swap(false, Ordering::SeqCst) {
            let _ = app.emit("download-progress", json!({
                "phase": "download",
                "pct": -1,
                "downloaded": downloaded,
                "total": total,
                "speed": 0,
                "eta": -1,
                "resumable": false,
                "pauseRefused": true
            }));
        }

        // Pause stops the loop but keeps the .part file + metadata so it can be
        // resumed (this session or after a restart). Report the paused state.
        if DOWNLOAD_PAUSED.load(Ordering::SeqCst) {
            drop(file);
            let pct = if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0).min(99.0) as i64
            } else {
                -1
            };
            let _ = app.emit("download-progress", json!({
                "phase": "paused",
                "pct": pct,
                "downloaded": downloaded,
                "total": total
            }));
            return Err("Paused".into());
        }

        let Some(chunk_result) = chunk_result else {
            // Nothing arrived in this slice. Keep the .part so the next run
            // resumes, but give up on a connection that has gone silent.
            if last_data.elapsed() >= STALL_TIMEOUT {
                drop(file);
                return Err(stop_early(
                    format!(
                        "The download stalled (no data for {} seconds). Resume to continue.",
                        STALL_TIMEOUT.as_secs()
                    ),
                    "The download stalled, and this server can't continue one. Download again to start over.",
                ));
            }
            continue;
        };
        last_data = std::time::Instant::now();

        let chunk = match chunk_result {
            Ok(c) => c,
            Err(e) => {
                // Keep the .part on a network error so it can be resumed later.
                drop(file);
                return Err(stop_early(
                    format!("Download stream error: {}", e),
                    "The download was cut off, and this server can't continue one. Download again to start over.",
                ));
            }
        };

        if let Err(e) = file.write_all(&chunk) {
            drop(file);
            return Err(write_error("the download", &user_data, &e));
        }

        downloaded += chunk.len() as u64;
        if downloaded > MAX_DOWNLOAD_BYTES {
            drop(file);
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            return Err(format!(
                "Stopped the download: the server sent more than {}, which no client is.",
                human_bytes(MAX_DOWNLOAD_BYTES)
            ));
        }

        if last_emit.elapsed() >= EMIT_INTERVAL {
            last_emit = std::time::Instant::now();

            let elapsed = start_time.elapsed().as_secs_f64().max(0.001);
            // Speed/ETA reflect only bytes fetched this session (not resumed ones).
            let speed = (downloaded - session_start_bytes) as f64 / elapsed; // bytes/sec
            let pct = if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0).min(99.0) as i64
            } else {
                -1
            };
            // saturating_sub: a server can deliver more bytes than Content-Length
            // claimed, which would otherwise wrap to a huge ETA.
            let eta = if total > 0 && speed > 0.0 {
                (total.saturating_sub(downloaded) as f64 / speed) as i64
            } else {
                -1
            };

            let _ = app.emit("download-progress", json!({
                "phase": "download",
                "pct": pct,
                "downloaded": downloaded,
                "total": total,
                "speed": speed as u64,
                "eta": eta
            }));
        }
    }

    // Checked here, unlike the early exits: the file is about to be promoted
    // and extracted, so the last megabyte has to be known to be on disk.
    file.flush().map_err(|e| write_error("the download", &user_data, &e))?;
    drop(file);

    if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
        return Err(CANCELLED.into());
    }

    // A stream that ends early without erroring (a proxy closing the connection,
    // for instance) would otherwise be promoted and extracted as a truncated
    // zip. Keep the .part so the next run resumes from here instead.
    if total > 0 && downloaded < total {
        return Err(stop_early(
            format!("Download ended early: got {} of {} bytes. Resume to finish it.", downloaded, total),
            "The download ended early, and this server can't continue one. Download again to start over.",
        ));
    }
    }
    resolved_etag
    };

    // Download finished — promote the completed .part to the real zip and drop
    // the now-obsolete resume metadata.
    fs::rename(&part_path, &client_zip)
        .map_err(|e| format!("Failed to finalize download: {}", e))?;
    let _ = fs::remove_file(&meta_path);

    // Verify the pin before anything is extracted or the old install is
    // touched. Only Radium has a build this launcher pins; a Vanilla zip comes
    // from a URL the user supplied, so there is nothing to compare it against.
    let pinned = match network {
        Network::Radium => EXPECTED_CLIENT_SHA256,
        Network::RecEos => Some(crate::receos::CLIENT_SHA256),
        _ => None,
    };
    {
        if let Some(expected) = pinned {
            let _ = app.emit("download-progress", json!({
                "phase": "extract",
                "pct": 0,
                "status": "Verifying download..."
            }));
            let zip_for_hash = client_zip.clone();
            let actual = tokio::task::spawn_blocking(move || sha256_file(&zip_for_hash))
                .await
                .map_err(|e| format!("Verification task failed: {}", e))??;
            if !digest_matches(&actual, expected) {
                // The bytes are not the build this launcher was tested with, so
                // they do not get to become executables on the user's disk.
                let _ = fs::remove_file(&client_zip);
                return Err(format!(
                    "The downloaded client does not match the expected build \
                     (expected {}, got {}). Nothing was installed.",
                    expected, actual
                ));
            }
        }
    }

    if let Some(damaged) = repair {
        return repair_from_download(&app, &client_zip, &client_dir, damaged).await;
    }

    // ── Phase 2: Extract ───────────────────────────────────────────────
    let _ = app.emit("download-progress", json!({
        "phase": "extract",
        "pct": 0,
        "status": "Preparing extraction..."
    }));

    // Extraction is minutes of synchronous file I/O — `std::io::copy` over
    // gigabytes, thousands of times. Run directly in this `async fn` it held a
    // tokio worker for the whole install, starving every other command and the
    // thumbnail pipeline sharing that runtime. `spawn_blocking` puts it on the
    // blocking pool where it belongs; the app handle is cloned in so progress
    // events still reach the frontend from there.
    let extracted = {
        let app = app.clone();
        let client_dir = client_dir.clone();
        let client_zip = client_zip.clone();
        tokio::task::spawn_blocking(move || {
            extract_client_zip(&client_zip, &client_dir, &mut |progress| {
                let _ = app.emit("download-progress", progress);
            })
        })
        .await
        .map_err(|e| format!("Extraction task failed: {}", e))?
    };

    // Whatever happened, the zip has done its job or can't: a fresh download
    // removes any leftover one before it starts, so keeping a multi-gigabyte
    // file around after a failure only costs the user the disk space.
    let _ = fs::remove_file(&client_zip);

    if let Err(e) = extracted {
        // One that stopped partway has removed the old install and cleared
        // what landed of the new one (see `extract_client_zip`), while the
        // config still names the old exe; one that stopped earlier left that
        // install alone. `forget_missing_install` tells the two apart.
        forget_missing_install(&app, network);
        return Err(e);
    }

    // Find the game's launch target in the extracted files.
    let Some(bat_path) = game::find_game_exe_for(network, &client_dir) else {
        // The old install was cleared to make room for this one, so the path
        // the config still names is gone. Recording it anyway, as this used
        // to, claimed a build for an install with nothing in it to run.
        forget_missing_install(&app, network);
        return Err("The download finished, but there was no game in it to launch. \
                    Nothing was recorded as installed."
            .into());
    };

    // Save the bat path and the installed client build id to config. Given a
    // few tries: the files are in place either way, but an install the config
    // has no record of reads as outdated on the very next check.
    let etag = resolved_etag.unwrap_or_default();
    let mut recorded = Ok(());
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        recorded = config::update(&app, |cfg| {
            // Always assign together so the fields never desync: if the
            // version couldn't be scraped this time, clear it rather than
            // leaving a stale value paired with the new build's ETag.
            cfg.set_client_install(
                network,
                bat_path.clone(),
                REQUIRED_CLIENT_BUILD.to_string(),
                resolved_version.clone(),
                etag.clone(),
            );
        });
        if recorded.is_ok() {
            break;
        }
    }
    if let Err(e) = recorded {
        return Err(format!("The client was installed, but the launcher couldn't record it. {}", e));
    }

    // Stella's client can't reach Stella without its patch. A pinned build
    // goes in now; anything else, or a fetch that failed, is left for the
    // UPDATE button, which the frontend shows once it has checked.
    let patch_installed = if network == Network::Stella {
        let _ = app.emit("download-progress", json!({
            "phase": "extract",
            "pct": 100,
            "status": "Getting Stella's patch..."
        }));
        crate::stella::adopt_pinned_patch(&app).await.unwrap_or(false)
    } else if network == Network::RecEos {
        let _ = app.emit("download-progress", json!({
            "phase": "extract",
            "pct": 100,
            "status": "Installing Rec EOS..."
        }));
        match crate::receos::update_patch(&app).await {
            Ok(_) => true,
            Err(e) => {
                crate::applog::backend("warn", "Rec EOS", format!("The client is installed, but the Rec EOS mod isn't yet: {e}"));
                false
            }
        }
    } else {
        false
    };

    let _ = app.emit("download-progress", json!({
        "phase": "done",
        "pct": 100
    }));

    Ok(json!({
        "success": true,
        "exePath": bat_path,
        "patchInstalled": patch_installed
    }))
}

/// Fetch what's missing of a download in pieces over several connections (see
/// `parallel_download`), with the same progress events, Pause, Cancel and
/// resume as a single-stream one. Ok once every byte is in `part_path`.
#[allow(clippy::too_many_arguments)]
async fn run_pieces(
    app: &tauri::AppHandle,
    http: reqwest::Client,
    url: &str,
    network: Network,
    part_path: &Path,
    meta_path: &Path,
    meta: PartMeta,
    restarted: bool,
) -> Result<(), String> {
    use crate::parallel_download::{fetch, FetchError, Outcome};
    let total = meta.total;
    let pct_of = |downloaded: u64| ((downloaded as f64 / total as f64) * 100.0).min(99.0) as i64;
    let already = total - crate::parallel_download::remaining(&meta.pieces);
    let _ = app.emit("download-progress", json!({
        "phase": "download",
        "pct": pct_of(already),
        "downloaded": already,
        "total": total,
        "speed": 0,
        "eta": -1,
        "resumable": true,
        "restarted": restarted
    }));

    let start = std::time::Instant::now();
    let progress = |p: crate::parallel_download::Progress| {
        let elapsed = start.elapsed().as_secs_f64().max(0.001);
        let speed = p.session_bytes as f64 / elapsed;
        let eta = if speed > 0.0 { (total.saturating_sub(p.downloaded) as f64 / speed) as i64 } else { -1 };
        let _ = app.emit("download-progress", json!({
            "phase": "download",
            "pct": pct_of(p.downloaded),
            "downloaded": p.downloaded,
            "total": total,
            "speed": speed as u64,
            "eta": eta
        }));
    };
    let save = |pieces: &[crate::parallel_download::Piece]| {
        write_part_meta(meta_path, &PartMeta { pieces: pieces.to_vec(), ..meta.clone() });
    };
    let outcome = fetch(
        http,
        url.to_string(),
        download_user_agent(network),
        meta.etag.clone(),
        total,
        part_path,
        meta.pieces.clone(),
        progress,
        save,
    )
    .await;
    match outcome {
        Ok(Outcome::Done) => Ok(()),
        Ok(Outcome::Paused) => {
            let downloaded = read_part_meta(meta_path)
                .map(|m| total.saturating_sub(crate::parallel_download::remaining(&m.pieces)))
                .unwrap_or(already);
            let _ = app.emit("download-progress", json!({
                "phase": "paused",
                "pct": pct_of(downloaded),
                "downloaded": downloaded,
                "total": total
            }));
            Err("Paused".into())
        }
        Ok(Outcome::Cancelled) => {
            let _ = fs::remove_file(part_path);
            let _ = fs::remove_file(meta_path);
            Err(CANCELLED.into())
        }
        Err(FetchError::Changed) => {
            let _ = fs::remove_file(part_path);
            let _ = fs::remove_file(meta_path);
            Err("The client on the server changed during the download. Download again to start over.".into())
        }
        Err(FetchError::Failed(message)) => Err(format!("{} Resume to continue.", message)),
    }
}

/// The end of a repair that downloaded the whole zip: take just the damaged
/// files from it. The zip itself goes with the repair's other leftovers.
async fn repair_from_download(
    app: &tauri::AppHandle,
    client_zip: &Path,
    client_dir: &str,
    damaged: Vec<crate::verify::FileRecord>,
) -> Result<Value, String> {
    let repaired = {
        let app = app.clone();
        let zip_path = client_zip.to_path_buf();
        let dir = client_dir.to_string();
        tokio::task::spawn_blocking(move || {
            let file = fs::File::open(&zip_path).map_err(|e| format!("Failed to open zip: {}", e))?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|e| format!("Failed to read zip archive: {}", e))?;
            crate::verify::repair_from_archive(&mut archive, Path::new(&dir), &damaged, &mut |progress| {
                let _ = app.emit("download-progress", progress);
            })
        })
        .await
        .map_err(|e| format!("Repair task failed: {}", e))??
    };
    let _ = app.emit("download-progress", json!({ "phase": "done", "pct": 100 }));
    Ok(json!({ "success": true, "repaired": repaired }))
}

/// Largest total the extracted client may occupy.
///
/// Nothing upstream promises a sane archive: the Radium zip is resolved from a
/// scraped page, and the Vanilla one is whatever URL the user typed into
/// Settings. Without a ceiling an archive that decompresses to far more than it
/// claims fills the disk before anything notices — the classic zip bomb, which
/// costs a few bytes of archive per gigabyte written.
///
/// The real client is a few gigabytes, so this leaves generous headroom while
/// still bounding the damage.
const MAX_EXTRACTED_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// Most entries the archive may hold.
const MAX_ENTRIES: usize = 200_000;

/// Clear the recorded install for `network` if its executable is gone.
///
/// Used after an extraction that failed or was cancelled. One that stopped
/// before touching the old install leaves its exe in place, and the record
/// stands; one that stopped partway has removed it, and a record naming a
/// missing exe would otherwise carry the old build id and version into the
/// next install check.
fn forget_missing_install(app: &tauri::AppHandle, network: Network) {
    let _lock = config::write_lock();
    let Ok(mut cfg) = config::ensure_config(app) else { return };
    let exe = cfg.game_exe_for(network);
    if exe.is_empty() || Path::new(exe).exists() {
        return;
    }
    cfg.clear_client_install(network);
    let _ = config::save_config(app, &cfg);
}

/// Extract the downloaded zip into `client_dir`, emitting progress as it goes.
///
/// Fails with [`CANCELLED`] when a cancel is seen, and with a message for
/// anything else. Nothing is touched until the archive has been checked, and
/// the old install is left alone if a cancel arrives before then. Past that
/// point the old install is gone, so a failure or cancel also removes what
/// this run had written: a half-extracted client is not one anybody can play,
/// and left in place it would be found and reported as installed. Runs on the
/// blocking pool — see the call site. `progress` is handed each
/// `download-progress` payload.
fn extract_client_zip(
    client_zip: &Path,
    client_dir: &str,
    progress: &mut dyn FnMut(Value),
) -> Result<(), String> {
    // Open and parse the archive BEFORE touching the existing install. Clearing
    // first meant a corrupt or truncated download wiped a working client and
    // then failed, leaving the user with nothing to launch and nothing to
    // roll back to.
    let zip_file =
        fs::File::open(client_zip).map_err(|e| format!("Failed to open zip: {}", e))?;
    let mut archive = zip::ZipArchive::new(zip_file)
        .map_err(|e| format!("Failed to read zip archive: {}", e))?;

    let entry_count = archive.len();
    if entry_count > MAX_ENTRIES {
        return Err(format!(
            "Refusing to extract: the archive declares {} entries, over the {} limit.",
            entry_count, MAX_ENTRIES
        ));
    }

    // The declared total is only a claim — it is checked again against bytes
    // actually written below — but rejecting up front avoids clearing a working
    // install for an archive that was never going to fit.
    let declared: u64 = (0..entry_count)
        .filter_map(|i| archive.by_index_raw(i).ok().map(|e| e.size()))
        .sum();
    if declared > MAX_EXTRACTED_BYTES {
        return Err(format!(
            "Refusing to extract: the archive expands to {}, over the {} limit.",
            human_bytes(declared),
            human_bytes(MAX_EXTRACTED_BYTES)
        ));
    }

    // Last moment a cancel can leave the old install as it was. One that came
    // in while the download was being verified would otherwise be noticed only
    // at the first entry below — after that install had been deleted.
    if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
        return Err(CANCELLED.into());
    }

    // The archive is readable and within budget, so the old install can go.
    //
    // A `false` here — the folder exists but holds nothing recognisable, e.g.
    // the remains of a run cancelled before the exe was written — is not worth
    // refusing over: extraction overwrites by name, and a folder the launcher
    // doesn't recognise as an install is not one it reports as installed
    // either. Deleting it anyway is the behaviour the guard exists to prevent.
    let was_client = dir_is_client_root(Path::new(client_dir));

    // Room for it, counting what clearing the old install gives back (see
    // [`reclaimable_bytes`]). Checked on the install
    // folder's drive, or the nearest folder of it that exists yet; the zip on
    // disk is already out of the free figure, so it needs no adding.
    let mut probe = Path::new(client_dir);
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }
    if let Some(free) = free_space(probe) {
        let reclaimed = reclaimable_bytes(Path::new(client_dir));
        check_space_with(probe, declared, free.saturating_add(reclaimed))?;
    }

    if Path::new(client_dir).exists() {
        let _ = safe_clear_client_dir(client_dir);
    }
    fs::create_dir_all(client_dir)
        .map_err(|e| format!("Failed to create client dir: {}", e))?;

    // Record what this archive is about to put in the folder before any of it
    // lands, so a cancel partway through — and every later uninstall or
    // reinstall — removes exactly these and nothing that was already there.
    // See [`INSTALL_MANIFEST`].
    let entries = recordable_entries(Path::new(client_dir), top_level_entries(&mut archive), was_client);
    write_install_manifest(Path::new(client_dir), &entries)
        .map_err(|e| format!("Failed to record the install: {}", e))?;
    // And every file's size and CRC-32, from the archive's own directory, for
    // "Verify game files" to check the install against later. See the
    // `verify` module.
    crate::verify::write_files_manifest(Path::new(client_dir), &crate::verify::record_files(&mut archive))
        .map_err(|e| format!("Failed to record the install: {}", e))?;
    // And that it is not finished yet, for as long as it isn't. See
    // [`INCOMPLETE_MARKER`].
    fs::write(Path::new(client_dir).join(INCOMPLETE_MARKER), b"")
        .map_err(|e| format!("Failed to record the install: {}", e))?;

    // From here on the old install is gone. If this run stops partway, what it
    // wrote goes too — the manifest above names exactly that — rather than
    // staying behind as a client the launcher would find and report installed.
    let result = write_entries(&mut archive, client_dir, progress).and_then(|()| {
        fs::remove_file(Path::new(client_dir).join(INCOMPLETE_MARKER))
            .map_err(|e| format!("Failed to finish the install: {}", e))
    });
    if result.is_err() {
        let _ = safe_clear_client_dir(client_dir);
    }
    result
}

/// Write every entry of `archive` into `client_dir`, emitting progress. Stops
/// with [`CANCELLED`] when a cancel is seen. See [`extract_client_zip`].
fn write_entries<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    client_dir: &str,
    progress: &mut dyn FnMut(Value),
) -> Result<(), String> {
    const EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

    let entry_count = archive.len();
    let mut written: u64 = 0;
    let mut last_emit = emit_now_baseline(EMIT_INTERVAL);

    for i in 0..entry_count {
        // Honor cancellation during extraction too — previously Cancel only
        // worked during the download phase.
        if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }

        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry {}: {}", i, e))?;

        let out_path = match entry.enclosed_name() {
            // The archive does not get to rewrite the launcher's own record of
            // what it installed; that record decides what an uninstall deletes.
            Some(p) if first_component(&p).is_some_and(|n| is_reserved_name(&n)) => continue,
            Some(p) => Path::new(client_dir).join(p),
            None => continue, // skip entries with unsafe paths
        };

        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create dir {:?}: {}", out_path, e))?;
        } else {
            // Ensure parent directory exists.
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create parent dir: {}", e))?;
            }

            let mut out_file = fs::File::create(&out_path)
                .map_err(|e| format!("Failed to create file {:?}: {}", out_path, e))?;

            // Copy through a capped reader rather than trusting `entry.size()`:
            // the header is written by whoever built the archive and a bomb
            // simply lies in it, so the limit has to apply to bytes that
            // actually land on disk.
            let remaining = MAX_EXTRACTED_BYTES - written;
            let copied = std::io::copy(&mut (&mut entry).take(remaining + 1), &mut out_file)
                .map_err(|e| write_error("the game's files", Path::new(client_dir), &e))?;
            if copied > remaining {
                drop(out_file);
                return Err(format!(
                    "Refusing to extract: the archive expands past the {} limit.",
                    human_bytes(MAX_EXTRACTED_BYTES)
                ));
            }
            written += copied;
        }

        // Emit extraction progress (throttled; a zip can hold thousands of entries).
        if last_emit.elapsed() >= EMIT_INTERVAL || i + 1 == entry_count {
            last_emit = std::time::Instant::now();
            let pct = ((i + 1) as f64 / entry_count as f64 * 100.0) as i64;
            let entry_name = entry.name().trim_end_matches('/').to_string();
            // Just the file/folder name (drop the archive path) for a compact,
            // readable "current file" display.
            let entry_base = entry_name
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_string();
            progress(json!({
                "phase": "extract",
                "pct": pct,
                "status": format!("Extracting: {} ({}/{})", entry_name, i + 1, entry_count),
                "entry": entry_base,
                "done": i + 1,
                "totalEntries": entry_count
            }));
        }
    }

    Ok(())
}

/// Round a byte count for an error message the user will read.
pub(crate) fn human_bytes(n: u64) -> String {
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: u64 = 1024 * 1024;
    if n >= GB {
        format!("{:.1} GB", n as f64 / GB as f64)
    } else {
        format!("{} MB", n / MB)
    }
}

// ─── Disk space ─────────────────────────────────────────────────────────────

/// Spare room kept on a drive past what a download or install needs: Windows
/// and everything else on the drive go on writing while it runs.
const SPACE_MARGIN: u64 = 512 * 1024 * 1024;

/// Free space on the drive holding `dir`, if the system can say. `dir` has to
/// exist.
#[cfg(target_os = "windows")]
pub(crate) fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut avail: u64 = 0;
    // SAFETY: `wide` is NUL-terminated; the out pointer is a valid u64.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(avail)
}
#[cfg(not(target_os = "windows"))]
pub(crate) fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// How many bytes short a drive with `free` is of `need` plus the margin, or
/// `None` when it has room.
fn space_short(need: u64, free: u64) -> Option<u64> {
    let want = need.saturating_add(SPACE_MARGIN);
    (free < want).then(|| want - free)
}

/// The drive a path is on, as a person names it ("C:"), or the path itself
/// where there is no drive letter.
fn drive_name(path: &Path) -> String {
    match path.components().next() {
        Some(std::path::Component::Prefix(p)) => p.as_os_str().to_string_lossy().to_string(),
        _ => path.display().to_string(),
    }
}

/// Whether two paths are on the same drive, as far as their names say. A
/// folder mounted into another drive counts as that drive: the check it feeds
/// then asks for both amounts on one drive, which only errs on the safe side.
fn same_drive(a: &Path, b: &Path) -> bool {
    drive_name(a).eq_ignore_ascii_case(&drive_name(b))
}

/// The space a client download and install still needs, per drive: the zip
/// goes to the launcher's data folder (`download_dir`), the game to
/// `install_dir`. Both on one drive, they are needed there together, since
/// the zip is only removed once the game is out of it.
fn space_needed(download_dir: &Path, download_left: u64, install_dir: &Path, install: u64) -> Vec<(std::path::PathBuf, u64)> {
    if same_drive(download_dir, install_dir) {
        vec![(download_dir.to_path_buf(), download_left.saturating_add(install))]
    } else {
        vec![(download_dir.to_path_buf(), download_left), (install_dir.to_path_buf(), install)]
    }
}

/// Refuse, with what to free and where, when a drive in `needs` hasn't the
/// room. A drive whose free space can't be read is let through: the write
/// itself still fails cleanly (see [`write_error`]).
fn check_space(needs: &[(std::path::PathBuf, u64)]) -> Result<(), String> {
    for (dir, need) in needs {
        if *need == 0 {
            continue;
        }
        let Some(free) = free_space(dir) else { continue };
        check_space_with(dir, *need, free)?;
    }
    Ok(())
}

/// [`check_space`] for one drive whose free space is already known.
fn check_space_with(dir: &Path, need: u64, free: u64) -> Result<(), String> {
    match space_short(need, free) {
        None => Ok(()),
        Some(short) => Err(format!(
            "Not enough disk space on {}: this needs about {} free and the drive has {}. Free up {} there, then try again.",
            drive_name(dir),
            human_bytes(need.saturating_add(SPACE_MARGIN)),
            human_bytes(free),
            human_bytes(short)
        )),
    }
}

/// Bytes in the files under `dir`, not following links. What can't be read
/// counts as nothing, which only makes a space check stricter.
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Bytes at `path` itself, a file or a folder. A link counts as nothing: it is
/// removed as a link (see [`remove_entry`]), which frees nothing.
fn entry_size(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => 0,
        Ok(m) if m.is_dir() => dir_size(path),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// What [`safe_clear_client_dir`] would free in `dir`: the files it removes
/// and nothing else. The player's own files beside the game stay, so counting
/// them would clear the old install for a new one that doesn't fit.
fn reclaimable_bytes(dir: &Path) -> u64 {
    if let Some(entries) = read_install_manifest(dir) {
        return entries.iter().map(|name| entry_size(&dir.join(name))).sum();
    }
    let top: u64 = if dir_is_client_root(dir) {
        CLIENT_FILES.iter().map(|name| entry_size(&dir.join(name))).sum()
    } else {
        0
    };
    top + nested_client(dir).map(|sub| dir_size(&sub)).unwrap_or(0)
}

/// Whether an I/O error is the disk being full.
pub(crate) fn is_disk_full(e: &std::io::Error) -> bool {
    // Windows: ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL. Elsewhere: ENOSPC.
    let codes: &[i32] = if cfg!(windows) { &[39, 112] } else { &[28] };
    e.raw_os_error().is_some_and(|c| codes.contains(&c))
}

/// The message for a failed write of `what` into `dir`: a full disk says so
/// in words, with the drive; anything else keeps the system's own text.
pub(crate) fn write_error(what: &str, dir: &Path, e: &std::io::Error) -> String {
    if is_disk_full(e) {
        format!("The disk is full: {} ran out of space. Free up some space on {}, then try again.", what, drive_name(dir))
    } else {
        format!("Failed to write {}: {}", what, e)
    }
}

// ─── Cancel download ────────────────────────────────────────────────────────

/// Signal cancellation of the current download. The download loop checks this
/// flag between chunks and will abort (deleting the partial file) if set.
///
/// If nothing is actively downloading — e.g. the user cancels a *paused*
/// download — there is no loop to observe the flag, so the partial file and its
/// resume metadata are removed here directly.
#[tauri::command(async)]
pub fn cancel_download(app: tauri::AppHandle, network: Option<String>) {
    DOWNLOAD_CANCELLED.store(true, Ordering::SeqCst);
    DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
    if !DOWNLOAD_IN_PROGRESS.load(Ordering::SeqCst) {
        if let Ok(user_data) = app.path().app_data_dir() {
            let stem = zip_stem(Network::parse(network.as_deref()));
            let _ = fs::remove_file(user_data.join(format!("{}.part", stem)));
            let _ = fs::remove_file(user_data.join(format!("{}.part.meta", stem)));
        }
    }
}

/// Signal a pause of the current download. The loop checks this flag between
/// chunks and stops, leaving the partial file in place so it can be resumed by
/// calling `download_client` again.
#[tauri::command(async)]
pub fn pause_download() {
    DOWNLOAD_PAUSED.store(true, Ordering::SeqCst);
}

/// Report whether an interrupted download can be resumed (a valid `.part` file
/// exists on disk), along with how many bytes are already downloaded and the
/// expected total. Used on launcher startup to offer to continue a download that
/// was in progress when the launcher was last closed.
#[tauri::command]
pub async fn resumable_download_info(app: tauri::AppHandle, network: Option<String>) -> Value {
    let user_data = match app.path().app_data_dir() {
        Ok(p) => p,
        Err(_) => return json!({ "resumable": false }),
    };
    let stem = zip_stem(Network::parse(network.as_deref()));
    let part_path = user_data.join(format!("{}.part", stem));
    let meta_path = user_data.join(format!("{}.part.meta", stem));

    if !part_path.exists() {
        return json!({ "resumable": false });
    }
    let downloaded = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    if downloaded == 0 {
        return json!({ "resumable": false });
    }
    let meta = read_part_meta(&meta_path);
    // A partial from a server that can't continue it (Stella's): Resume would
    // start from nothing, so it isn't offered, and the gigabytes it holds are
    // let go rather than kept for a download that can't use them.
    if meta.as_ref().is_some_and(|m| !m.resumable) && !DOWNLOAD_IN_PROGRESS.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
        return json!({ "resumable": false });
    }
    let total = meta.as_ref().map(|m| m.total).unwrap_or(0);
    // A pieced download's file is full size from the start; its pieces say
    // how much of it is there.
    let downloaded = match &meta {
        Some(m) if !m.pieces.is_empty() => m.total.saturating_sub(crate::parallel_download::remaining(&m.pieces)),
        _ => downloaded,
    };

    json!({
        "resumable": true,
        "downloaded": downloaded,
        "total": total
    })
}

// ─── Uninstall client ───────────────────────────────────────────────────────

/// Remove the game client directory and clear the saved exe path from config.
#[tauri::command]
pub async fn uninstall_client(
    app: tauri::AppHandle,
    network: Option<String>,
) -> Result<Value, String> {
    match uninstall_client_impl(app, Network::parse(network.as_deref())).await {
        Ok(val) => Ok(val),
        Err(err) => Ok(json!({ "success": false, "error": err })),
    }
}

async fn uninstall_client_impl(
    app: tauri::AppHandle,
    network: Network,
) -> Result<Value, String> {
    // Vanilla's game lives in Vanilla's launcher's folder; uninstalled the
    // way that launcher does it.
    if network == Network::Vanilla {
        crate::vanilla_game::uninstall(&app).await?;
        config::update(&app, |cfg| cfg.clear_client_install(network))?;
        return Ok(json!({ "success": true }));
    }
    if game::game_running(&app) {
        return Err("Cannot uninstall while the game is running.".into());
    }
    // A running download or extraction is writing into the folder this would
    // delete, and would then record an install that is no longer there. Held
    // for the whole uninstall rather than only checked: one started while the
    // files were being deleted did exactly that, and the game could be
    // launched from a folder half gone.
    let _guard = claim_client_task()
        .map_err(|_| "Cannot uninstall while a download or file check is in progress.".to_string())?;

    let cfg = config::current(&app);
    let client_dir = config::get_client_dir_for(&app, &cfg, network);

    #[cfg(target_os = "linux")]
    crate::linux::guard_client_cleanup(&app, Path::new(&client_dir))?;
    if Path::new(&client_dir).exists() {
        // Deleting a multi-gigabyte install is seconds of synchronous I/O, so
        // it goes to the blocking pool rather than parking a tokio worker.
        let dir = client_dir.clone();
        let cleared = tokio::task::spawn_blocking(move || safe_clear_client_dir(&dir))
            .await
            .map_err(|e| format!("Uninstall task failed: {}", e))?
            .map_err(|e| format!("Failed to clear client dir: {}", e))?;

        // The folder is there but holds nothing this launcher recognises as a
        // game install, so the safety guard refused to delete anything. Say so
        // and leave the config alone: clearing it here is what used to leave
        // the UI reporting "not installed" over gigabytes still on disk.
        if !cleared {
            return Err(format!(
                "Nothing was removed: '{}' has no game client directly in it, so it \
                 was left untouched in case it is not a client folder. Delete it \
                 yourself if it is.",
                client_dir
            ));
        }
    }

    // Clear relevant config fields. Not the Defender exclusion: that is still
    // in Windows whether or not the files are, and clearing it here is what
    // used to leave it there with nothing on record to remove it by. The
    // uninstall dialog offers to remove it (`remove_defender_exclusion`).
    config::update(&app, |cfg| cfg.clear_client_install(network))?;
    if network == Network::Stella {
        crate::stella::remove_patch(&app);
    }

    Ok(json!({ "success": true }))
}

// ─── Check install ──────────────────────────────────────────────────────────

/// Check whether the game client is installed and return its status.
///
/// Verifies that the saved `gameExePath` exists and lives inside the client
/// directory. Falls back to searching for `RecRoom_ScreenMode.bat` if the
/// config path is stale.
#[tauri::command]
pub async fn check_install(
    app: tauri::AppHandle,
    network: Option<String>,
) -> Result<Value, String> {
    let cfg = config::current(&app);
    let network = Network::parse(network.as_deref());
    let client_dir = config::get_client_dir_for(&app, &cfg, network);

    let mut exe_path = cfg.game_exe_for(network).to_string();

    // Verify the configured path is valid and inside client_dir.
    if !exe_path.is_empty()
        && (!config::path_is_inside_dir(&exe_path, &client_dir) || !Path::new(&exe_path).exists())
    {
        exe_path = String::new();
    }

    // Try to locate the bat file if the config path was empty or invalid.
    // This walks the install tree, so on the miss path — which is the one that
    // costs anything — it runs on the blocking pool. The hit path above does no
    // I/O beyond two `exists()` calls and stays here.
    if exe_path.is_empty() {
        let dir = client_dir.clone();
        exe_path = tokio::task::spawn_blocking(move || game::find_game_exe_for(network, &dir))
            .await
            .map_err(|e| format!("Install scan failed: {}", e))?
            .unwrap_or_default();
    }

    // A folder an extraction never finished writing holds half a client,
    // whatever exe it happens to contain. See [`INCOMPLETE_MARKER`].
    let incomplete = install_incomplete(&client_dir);
    let installed = !incomplete && !exe_path.is_empty() && Path::new(&exe_path).exists();
    // An install this launcher made — its file list is still in the folder —
    // whose game executable has gone. That is a damaged client rather than no
    // client: Verify Files can put the missing files back, where offering a
    // fresh download would throw away the gigabytes that are still fine.
    let needs_repair = !installed && !incomplete && crate::verify::has_files_manifest(&client_dir);
    let is_running = game::game_running(&app);

    // A client installed under a different build id (or with no recorded build,
    // e.g. installed by an older launcher) is outdated and needs re-downloading.
    // Only Radium has a launcher-tracked build id; a Vanilla install comes from
    // a user-supplied zip with no build feed, so it is never flagged outdated.
    let client_outdated = installed
        && network == Network::Radium
        && cfg.client_build != REQUIRED_CLIENT_BUILD;

    // Vanilla's PC build runs only through Vanilla's own launcher (its
    // anti-cheat only trusts a session that launcher creates). Rec EOS
    // downloads the game files into that launcher's game folder
    // (`vanilla_game`); the launcher signs the install off and launches it.
    // "Installed" means the launcher is there and has recorded the game.
    let vanilla_launcher = (network == Network::Vanilla).then(game::find_vanilla_launcher).flatten();
    let (installed, needs_repair, exe_path, client_dir) = if network == Network::Vanilla {
        // The folder shown is where Vanilla's launcher keeps the game (its
        // `installDirectory`\Vanilla), not Rec EOS's old client-vanilla folder.
        let game_dir = game::vanilla_launcher_game_dir().unwrap_or(client_dir);
        let game_ok = vanilla_launcher.is_some() && crate::vanilla_game::game_installed();
        let exe = if game_ok {
            Path::new(&game_dir).join("RecRoom.exe").to_string_lossy().to_string()
        } else {
            String::new()
        };
        (game_ok, false, exe, game_dir)
    } else {
        (installed, needs_repair, exe_path, client_dir)
    };
    let client_version = if network == Network::Vanilla {
        crate::vanilla_game::installed_version().unwrap_or_default()
    } else {
        cfg.client_version_for(network).to_string()
    };

    Ok(json!({
        "installed": installed,
        "exePath": exe_path,
        "clientDir": client_dir,
        "isRunning": is_running,
        "clientOutdated": client_outdated,
        "clientVersion": client_version,
        "network": network.as_str(),
        // Vanilla only: whether Vanilla's own launcher is installed (the game
        // can't be downloaded or played without it).
        "launcherInstalled": vanilla_launcher.is_some(),
        // A client folder the launcher renamed out of the way because it held
        // another network's client. Reported so the UI can tell the user where
        // those files went instead of silently leaving them on disk.
        "orphanedClientDir": cfg.orphaned_client_dir,
        // An install that was interrupted and needs downloading again.
        "incomplete": incomplete,
        // An install that is there but missing files, its executable among
        // them. See `needs_repair` above.
        "needsRepair": needs_repair,
        // Surfaced so the frontend can log the concrete build mismatch behind an
        // "outdated" verdict instead of an opaque message.
        "clientBuild": cfg.client_build_for(network),
        "requiredBuild": REQUIRED_CLIENT_BUILD,
        // Stella's patch lives outside the client folder, so an antivirus has
        // to be told about both. See `config::exclusion_dirs_for`.
        "patchDir": (network == Network::Stella).then(|| {
            crate::stella::patch_path(&app)
                .parent()
                .map(|d| d.to_string_lossy().to_string())
        }).flatten(),
        // Whether this client's folders are excluded from Windows Defender,
        // and which folders the launcher has excluded for this network (the
        // ones it would take out, which differ after the client has moved).
        // Worked out by the backend; the page's own copy can be stale.
        "avExcluded": cfg.defender_excluded_for(network),
        "defenderDirs": cfg.defender_dirs_for(network),
    }))
}

// ─── Vanilla launcher install ────────────────────────────────────────────────

/// Vanilla's launcher updater manifest (Tauri v2 format), public and keyless.
/// It always names the latest launcher build, so we read the installer URL from
/// here rather than hardcoding a version that would go stale on every update.
pub(crate) const VANILLA_MANIFEST_URL: &str = "https://api.vanillarec.net/launcher/manifest";

/// The only host the manifest may send us to for the installer. Both the
/// manifest and the installer must be Vanilla's own API over https.
const VANILLA_API_HOST: &str = "api.vanillarec.net";

/// Vanilla's minisign update public key (key id 81338976FC4BFAF0), read from
/// their launcher binary. The installer the manifest points at is signed with
/// the matching private key; an installer that doesn't verify against this is
/// never written to disk or run — the same bar `updater::download_update`
/// holds our own installer to. This is integrity only (is this really
/// Vanilla's installer), not a claim about what the installer then does.
const VANILLA_UPDATE_PUBLIC_KEY: &str =
    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDgxMzM4OTc2RkM0QkZBRjAKUldUdytrdjhkb2t6Z1Zpb0RRNXM5TWltMHFka0EzMjFTRlczV29VNmpYWUZOTHoxU3YwWkFZVncK";

/// Largest launcher installer accepted. 1.0.17 is ~106 MB; this leaves room to
/// grow while still refusing anything absurd.
const MAX_VANILLA_MSI_BYTES: u64 = 512 * 1024 * 1024;

/// Temp filename prefix for the downloaded launcher installer.
const VANILLA_MSI_PREFIX: &str = "VanillaLauncherSetup_";

/// Delete launcher installers left in temp by earlier installs. Windows keeps
/// its own cached copy once an MSI is installed, so the ~106 MB temp file is
/// dead weight afterwards. Only our own prefix, only `.msi`, only files older
/// than an hour — so the one this run just wrote (and any a concurrent install
/// is still using) is left alone. Best-effort: a locked file stays.
fn clean_stale_vanilla_msis(temp_dir: &Path) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let Ok(entries) = fs::read_dir(temp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(VANILLA_MSI_PREFIX) || !name.ends_with(".msi") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|age| age > MAX_AGE)
            .unwrap_or(false);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether `url` is Vanilla's own API over https with nothing funny in it.
fn is_vanilla_api_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str() == Some(VANILLA_API_HOST)
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// Verify Vanilla's installer bytes against its manifest `signature` using
/// [`VANILLA_UPDATE_PUBLIC_KEY`]. Same minisign scheme as our own updater.
fn verify_vanilla_signature(installer: &[u8], signature: &str) -> Result<(), String> {
    use base64::Engine;
    let decode = |text: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(text.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
    };
    let key = decode(VANILLA_UPDATE_PUBLIC_KEY)
        .and_then(|text| minisign_verify::PublicKey::decode(&text).ok())
        .ok_or("Vanilla's update key is unreadable, so the installer wasn't run.")?;
    let signature = decode(signature)
        .and_then(|text| minisign_verify::Signature::decode(&text).ok())
        .ok_or("Vanilla's installer signature is unreadable, so it wasn't run.")?;
    key.verify(installer, &signature, false).map_err(|_| {
        "Vanilla's installer didn't match its signature, so it wasn't run. \
         Install it from vanillarec.net/download instead."
            .to_string()
    })
}

/// Download Vanilla's launcher installer (the latest the manifest names) and
/// start it. The game runs only through Vanilla's launcher (anti-cheat), so
/// this is how Rec EOS gets a user set up without sending them off to a web
/// page. The installer is verified against Vanilla's update key before it is
/// written anywhere it could run, then started via `msiexec` so Windows shows
/// the normal install UI and handles elevation. We do not wait for or script
/// the install — the user clicks through it — and we never pass silent flags.
#[tauri::command]
pub async fn install_vanilla_launcher(app: tauri::AppHandle) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    let _ = crate::linux::resolve(&app, Network::Vanilla)?;
    if client_busy() {
        return Err("Wait for the current download or file check to finish first.".into());
    }
    // The Cancel button on the shared progress panel calls `cancel_download`,
    // which sets this flag; clear any stale value so the loop below starts fresh
    // and honours a fresh press.
    DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);

    // No total timeout: it would cap the whole ~106 MB download to one deadline
    // and fail slow connections. A per-request timeout bounds the manifest and
    // the installer's headers; a stall cutoff in the stream loop bounds the body.
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Couldn't start the download: {}", e))?;

    // 1. Manifest → the latest installer's URL and signature.
    let manifest: Value = {
        let resp = client
            .get(VANILLA_MANIFEST_URL)
            .header("User-Agent", "RecEOS-Launcher")
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("Couldn't reach Vanilla's update server: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!(
                "Vanilla's update server answered HTTP {}.",
                resp.status().as_u16()
            ));
        }
        let body = crate::server::read_capped(resp, crate::server::MAX_API_BYTES)
            .await
            .map_err(|e| format!("Couldn't read Vanilla's update manifest: {}", e))?;
        serde_json::from_slice(&body)
            .map_err(|e| format!("Vanilla's update manifest was unreadable: {}", e))?
    };

    let platform = manifest
        .get("platforms")
        .and_then(|p| p.get("windows-x86_64"))
        .ok_or("Vanilla's manifest lists no Windows installer.")?;
    let url = platform
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let signature = platform
        .get("signature")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let version = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if url.is_empty() || signature.is_empty() {
        return Err("Vanilla's manifest didn't include a signed installer.".into());
    }
    if !is_vanilla_api_url(&url) {
        return Err(
            "Vanilla's manifest pointed the installer somewhere unexpected, so nothing was downloaded."
                .into(),
        );
    }

    // 2. Stream the installer, reporting progress to the existing download UI.
    // The send is bounded so a server that accepts the connection but never
    // sends headers can't hang here; the body is bounded by the stall cutoff.
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.get(&url).header("User-Agent", "RecEOS-Launcher").send(),
    )
    .await
    .map_err(|_| "Vanilla's launcher download didn't start in time.".to_string())?
    .map_err(|e| format!("Couldn't download Vanilla's launcher: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Vanilla's launcher download failed: HTTP {}",
            resp.status().as_u16()
        ));
    }
    let total = resp.content_length().unwrap_or(0);
    if total > MAX_VANILLA_MSI_BYTES {
        return Err("Vanilla's installer is far larger than expected; nothing was downloaded.".into());
    }
    let _ = app.emit(
        "download-progress",
        json!({ "phase": "download", "pct": 0, "downloaded": 0, "total": total, "status": "Downloading Vanilla Launcher..." }),
    );

    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut bytes: Vec<u8> = Vec::with_capacity(total.min(MAX_VANILLA_MSI_BYTES) as usize);
    let start = std::time::Instant::now();
    let mut last_emit = std::time::Instant::now();
    // Wait on each chunk in short slices so Cancel (a flag) is noticed promptly,
    // and a connection that goes quiet without closing hits the stall cutoff
    // rather than hanging forever. Same shape as the client download loop.
    let mut last_data = std::time::Instant::now();
    loop {
        let chunk = match tokio::time::timeout(FLAG_POLL_INTERVAL, stream.next()).await {
            Ok(Some(c)) => {
                Some(c.map_err(|e| format!("Vanilla's launcher download was interrupted: {}", e))?)
            }
            Ok(None) => break,
            Err(_) => None,
        };

        if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }

        let Some(chunk) = chunk else {
            if last_data.elapsed() >= STALL_TIMEOUT {
                return Err(format!(
                    "Vanilla's launcher download stalled (no data for {} seconds).",
                    STALL_TIMEOUT.as_secs()
                ));
            }
            continue;
        };
        last_data = std::time::Instant::now();

        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > MAX_VANILLA_MSI_BYTES {
            return Err("Vanilla's installer is far larger than expected; nothing was installed.".into());
        }
        if last_emit.elapsed() >= std::time::Duration::from_millis(100) {
            last_emit = std::time::Instant::now();
            let downloaded = bytes.len() as u64;
            let pct = if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0).min(99.0) as i64
            } else {
                -1
            };
            let secs = start.elapsed().as_secs_f64().max(0.001);
            let speed = (downloaded as f64 / secs) as u64;
            let eta = if total > downloaded && speed > 0 {
                ((total - downloaded) / speed) as i64
            } else {
                -1
            };
            let _ = app.emit(
                "download-progress",
                json!({ "phase": "download", "pct": pct, "downloaded": downloaded, "total": total, "speed": speed, "eta": eta }),
            );
        }
    }

    // 3. Verify against Vanilla's update key before the bytes touch disk.
    verify_vanilla_signature(&bytes, &signature)?;

    // 4. Write to a fresh, unpredictably-named temp file and start the installer.
    let _ = app.emit(
        "download-progress",
        json!({ "phase": "extract", "pct": 100, "status": "Starting the installer..." }),
    );
    let unique = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    #[cfg(target_os = "linux")]
    let temp_dir = {
        let directory = crate::linux::resolve(&app, Network::Vanilla)?.compat_data;
        fs::create_dir_all(&directory).map_err(|e| format!("Cannot create Vanilla's Proton directory: {e}"))?;
        directory
    };
    #[cfg(not(target_os = "linux"))]
    let temp_dir = std::env::temp_dir();
    clean_stale_vanilla_msis(&temp_dir);
    let msi_path = temp_dir.join(format!("{}{}.msi", VANILLA_MSI_PREFIX, unique));
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&msi_path)
            .map_err(|e| format!("Couldn't save the installer: {}", e))?;
        file.write_all(&bytes)
            .map_err(|e| format!("Couldn't save the installer: {}", e))?;
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // `msiexec /i` shows Windows' own install UI and raises the UAC prompt
        // itself. Detached so it outlives this command.
        std::process::Command::new("msiexec.exe")
            .arg("/i")
            .arg(&msi_path)
            .creation_flags(0x00000008) // DETACHED_PROCESS
            .spawn()
            .map_err(|e| format!("Couldn't start the installer: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        {
            let runtime = crate::linux::resolve(&app, Network::Vanilla)?;
            let msi = runtime.windows_path(&msi_path)?;
            let child = runtime.spawn(
                std::path::Path::new("msiexec.exe"),
                &["/i".into(), msi],
                &temp_dir,
            )?;
            crate::linux::reap(child);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &msi_path;
            return Err("Installing Vanilla's launcher is only supported on Windows.".into());
        }
    }

    let _ = app.emit("download-progress", json!({ "phase": "done", "pct": 100 }));
    Ok(json!({ "success": true, "version": version }))
}

// ─── Open client folder ─────────────────────────────────────────────────────

/// Open the game client directory in the system file explorer.
#[tauri::command]
pub async fn open_client_folder(app: tauri::AppHandle, network: Option<String>) -> bool {
    let cfg = config::current(&app);
    let client_dir = config::get_client_dir_for(&app, &cfg, Network::parse(network.as_deref()));

    if !Path::new(&client_dir).exists() {
        return false;
    }
    reveal_folder(Path::new(&client_dir));
    true
}

/// Show a folder in the system file explorer.
///
/// `explorer.exe` is named by its full path rather than resolved through
/// `PATH` (which searches the current directory first on Windows), so a file
/// dropped beside the launcher cannot stand in for it.
pub fn reveal_folder(dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        // explorer.exe lives beside System32 rather than in it; the
        // fallback covers an install that doesn't match either spelling.
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let explorer = format!(r"{}\explorer.exe", root.trim_end_matches('\\'));
        let explorer = if Path::new(&explorer).exists() {
            explorer
        } else {
            "explorer".to_string()
        };
        let _ = std::process::Command::new(explorer).arg(dir).spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(child) = crate::linux::system_command("xdg-open").arg(dir).spawn() {
            crate::linux::reap(child);
        }
    }
}

// ─── Select folder dialog ───────────────────────────────────────────────────

/// Show a native folder picker dialog and return the selected path.
#[tauri::command]
pub async fn select_folder(network: Option<String>) -> Result<Option<String>, String> {
    let title = match Network::parse(network.as_deref()) {
        Network::Radium => "Select Radium Client Install Folder",
        Network::Vanilla => "Select Vanilla Client Install Folder",
        Network::Stella => "Select Stella Client Install Folder",
        Network::RecEos => "Select Rec EOS Client Install Folder",
    };
    // The dialog blocks until the user answers, which can be minutes. On the
    // blocking pool, so it doesn't hold an async worker other commands and the
    // thumbnail pipeline are queued behind.
    let folder = tokio::task::spawn_blocking(move || rfd::FileDialog::new().set_title(title).pick_folder())
        .await
        .map_err(|e| format!("Folder picker failed: {}", e))?;

    // The pick itself is what gets saved. The client goes in a subfolder of
    // it named for the network, which `config::custom_client_dir` adds
    // wherever the folder is resolved.
    Ok(folder.map(|p| p.to_string_lossy().to_string()))
}

// ─── Default client directory ───────────────────────────────────────────────

/// Where `network`'s client goes for an install location of `folder`: its
/// subfolder for a custom location, else the default folder. So Settings
/// shows the folder the client is really in, and checks a new pick against
/// the other networks' folders the way the backend will.
#[tauri::command(async)]
pub fn resolve_client_dir(app: tauri::AppHandle, network: Option<String>, folder: Option<String>) -> String {
    config::resolve_install_dir(
        folder.as_deref().unwrap_or("").trim(),
        Network::parse(network.as_deref()),
        &config::app_data_dir(&app),
    )
}

/// Return the default client directory path (`<app_data_dir>/client`).
#[tauri::command(async)]
pub fn get_default_client_dir(app: tauri::AppHandle, network: Option<String>) -> String {
    let app_data_dir = app.path().app_data_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let folder = config::default_client_folder(Network::parse(network.as_deref()));
    app_data_dir.join(folder).to_string_lossy().to_string()
}

/// Distinctive Rec Room game files. The presence of any one marks a directory
/// as a game installation. Kept narrow (exe / data folders / launch scripts) so
/// unrelated folders are never mistaken for an install.
const SENTINEL_FILES: [&str; 7] = [
    "Recroom_Release.exe",
    "Recroom_Release_Data",
    "RecRoom.exe",
    "RecRoom_ScreenMode.bat",
    "RecRoom_VR.bat",
    "RecRoom_VRMode.bat",
    "RecRoom_Data",
];

/// Whether `dir` is broad enough that operating on it would reach far beyond a
/// game install — a drive root, a system directory, or a well-known user
/// folder.
///
/// Deletion is already protected by `safe_clear_client_dir`, but that check
/// deliberately passes for a *non-existent* directory and says nothing about
/// scope. Adding a Windows Defender exclusion is the opposite problem: the
/// directory always exists, and the danger is picking one so broad that the
/// exclusion disables real-time protection for most of the disk. Choosing `C:\`
/// as the install folder is a couple of clicks in the folder picker.
pub fn is_overly_broad_dir(dir: &str) -> bool {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return true;
    }

    let normalized = trimmed.replace('/', "\\");
    let without_trailing = normalized.trim_end_matches('\\');

    // "C:", "C:\" or a bare UNC share root.
    if without_trailing.len() <= 2 || without_trailing == "\\\\" {
        return true;
    }

    let lower = without_trailing.to_lowercase();

    // Any directory this shallow is a top-level system or profile folder.
    const DENY_SUFFIXES: &[&str] = &[
        "\\windows",
        "\\program files",
        "\\program files (x86)",
        "\\programdata",
        "\\users",
        "\\users\\public",
        "\\system32",
        "\\appdata",
        "\\appdata\\local",
        "\\appdata\\locallow",
        "\\appdata\\roaming",
        "\\appdata\\local\\temp",
    ];
    if DENY_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }

    // A user's profile root and its common folders: "C:\Users\<name>" is three
    // components, so anything at or above that depth under Users is too broad.
    let components: Vec<&str> = lower
        .trim_start_matches('\\')
        .split('\\')
        .filter(|c| !c.is_empty())
        .collect();
    if components.len() <= 2 && components.first().map(|c| c.contains(':')).unwrap_or(false) {
        // e.g. "c:\downloads" — a top-level folder on a drive.
        return true;
    }
    if components.len() <= 3 && components.get(1).map(|c| *c == "users").unwrap_or(false) {
        // e.g. "c:\users\abdullah"
        return true;
    }
    // The profile's own well-known folders: Downloads and the Desktop are
    // where downloaded executables land, so they are the last places real-time
    // protection should be switched off for.
    const PROFILE_FOLDERS: [&str; 8] = [
        "desktop", "documents", "downloads", "music", "pictures", "videos", "onedrive", "saved games",
    ];
    if components.len() == 4
        && components[1] == "users"
        && PROFILE_FOLDERS.contains(&components[3])
    {
        return true;
    }

    false
}

/// The launcher's record of what an extraction put in the client folder, kept
/// in that folder: one line per top-level file or folder the archive created.
///
/// Clearing an install used to mean guessing. It deleted a fixed list of
/// Unity file names, and then any subfolder with a Rec Room executable
/// anywhere up to four levels down — so an install folder pointed at, say,
/// `D:\Games`, which is a couple of clicks in the folder picker, would have
/// taken `D:\Games\SteamLibrary` with it on the first download or uninstall,
/// because the real Rec Room sits in `steamapps\common` underneath. With this
/// file an install removes exactly what it added. The old guesswork is kept,
/// narrowed, only for installs made before the file existed.
const INSTALL_MANIFEST: &str = ".receos-install";

/// Present in the client folder while an extraction is writing it.
///
/// The extraction clears up after itself when it fails, but not when the
/// launcher is closed or loses power partway: the old install is gone by then,
/// the folder holds half of the new one, and the config still names the old
/// exe — often at the very path the new one is half written to. Without this
/// the next start found that exe and reported a broken client as installed.
const INCOMPLETE_MARKER: &str = ".receos-install-incomplete";

/// What the launcher's own files were called before it became Rec EOS
/// Launcher, beside what they are called now: (old, new).
fn legacy_names() -> [(&'static str, &'static str); 3] {
    [
        (".radium-install", INSTALL_MANIFEST),
        (".radium-install-incomplete", INCOMPLETE_MARKER),
        (".radium-files", crate::verify::FILES_MANIFEST),
    ]
}

/// Give an install made under the old names the new ones. Done wherever the
/// files are read, so every existing install picks it up on its own the first
/// time the launcher looks at it. Where both names exist the new file wins and
/// the old one is removed.
pub(crate) fn adopt_legacy_names(dir: &Path) {
    for (old, new) in legacy_names() {
        let old_path = dir.join(old);
        if !old_path.is_file() {
            continue;
        }
        let new_path = dir.join(new);
        if new_path.exists() {
            let _ = fs::remove_file(&old_path);
        } else {
            let _ = fs::rename(&old_path, &new_path);
        }
    }
}

/// Whether `name` is one of the launcher's own files in the client folder,
/// under its current name or its old one. Case-blind, as Windows paths are:
/// an archive entry spelled `.RECEOS-INSTALL` would land on the same file.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    legacy_names()
        .iter()
        .any(|(old, new)| name.eq_ignore_ascii_case(old) || name.eq_ignore_ascii_case(new))
}

/// Whether an extraction into `client_dir` started and never finished. See
/// [`INCOMPLETE_MARKER`].
pub fn install_incomplete(client_dir: &str) -> bool {
    if client_dir.is_empty() {
        return false;
    }
    adopt_legacy_names(Path::new(client_dir));
    Path::new(client_dir).join(INCOMPLETE_MARKER).exists()
}

/// The first component of an archive path, if it is a plain name.
fn first_component(path: &Path) -> Option<String> {
    match path.components().next()? {
        std::path::Component::Normal(name) => Some(name.to_string_lossy().to_string()),
        _ => None,
    }
}

/// Every distinct top-level name the archive will create, in archive order.
fn top_level_entries<R: Read + std::io::Seek>(archive: &mut zip::ZipArchive<R>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index_raw(i) else { continue };
        let Some(name) = entry.enclosed_name().as_deref().and_then(first_component) else { continue };
        if !is_reserved_name(&name) && seen.insert(name.to_lowercase()) {
            out.push(name);
        }
    }
    out
}

/// A manifest line that names a single entry directly inside the client
/// folder: no separators, no drive, no `.` or `..`. Anything else is ignored
/// on read, so a damaged or hand-edited manifest can never reach outside it.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !is_reserved_name(name)
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(|c| c.is_control())
}

/// The archive's top-level names that an install into `dir` may record as its
/// own. If a name is already in the folder after the old install was cleared,
/// the extraction merges into it, and recording it would have a later
/// uninstall take the whole thing. In a folder like `D:\Games` that is
/// somebody's `MonoBleedingEdge` or `BepInEx`. Such a name is kept off the
/// record unless the folder was a client before this install
/// (`was_client`). Then it is an old build's leftover, game files like
/// the rest.
fn recordable_entries(dir: &Path, entries: Vec<String>, was_client: bool) -> Vec<String> {
    if was_client {
        return entries;
    }
    entries
        .into_iter()
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_err())
        .collect()
}

fn write_install_manifest(dir: &Path, entries: &[String]) -> std::io::Result<()> {
    let mut text = String::new();
    for name in entries.iter().filter(|n| is_plain_name(n)) {
        text.push_str(name);
        text.push('\n');
    }
    fs::write(dir.join(INSTALL_MANIFEST), text)
}

/// Add `names` (top-level entries something wrote into the client after the
/// install, such as the Rec EOS mod's files) to the install's record, so an
/// uninstall takes them too. An install with no record is left without one.
pub(crate) fn add_install_entries(dir: &Path, names: &[String]) {
    let Some(mut entries) = read_install_manifest(dir) else { return };
    let mut changed = false;
    for name in names.iter().filter(|n| is_plain_name(n)) {
        if !entries.iter().any(|e| e.eq_ignore_ascii_case(name)) {
            entries.push(name.clone());
            changed = true;
        }
    }
    if changed {
        let _ = write_install_manifest(dir, &entries);
    }
}

/// The recorded entries, or `None` for an install made before the manifest
/// existed (or one whose manifest can't be read).
fn read_install_manifest(dir: &Path) -> Option<Vec<String>> {
    adopt_legacy_names(dir);
    let text = fs::read_to_string(dir.join(INSTALL_MANIFEST)).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|n| is_plain_name(n))
            .map(str::to_string)
            .collect(),
    )
}

/// Remove one entry inside the client folder, file or folder alike. A link is
/// removed as a link: `remove_dir_all` on a junction would otherwise follow it
/// out of the folder.
fn remove_entry(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(meta) if meta.is_dir() => {
            let _ = fs::remove_dir(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Whether a launch target or the game's data folder sits directly in `dir`.
/// No recursion: this decides whether `dir` itself is a nested copy of the
/// client, not whether a game is somewhere beneath it.
fn dir_is_client_root(dir: &Path) -> bool {
    SENTINEL_FILES.iter().any(|name| dir.join(name).exists())
}

/// The subfolder directly inside `dir` holding the client this launcher would
/// launch, if that is where it is. See [`safe_clear_client_dir`].
fn nested_client(dir: &Path) -> Option<std::path::PathBuf> {
    crate::game::find_game_exe(&dir.to_string_lossy())
        .map(std::path::PathBuf::from)
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .filter(|sub| sub.parent() == Some(dir))
        .filter(|sub| dir_is_client_root(sub))
}

/// What a client install with no record of its own puts at the top of its
/// folder. Only these are cleared there, and only where the client is.
const CLIENT_FILES: &[&str] = &[
    "Recroom_Release.exe",
    "Recroom_Release_Data",
    "GameAssembly.dll",
    "steam_appid.txt",
    "RecRoom.exe",
    "UnityPlayer.dll",
    "UnityCrashHandler64.exe",
    "Radeon.Core.BasePatch.dll",
    "RecRoom_ScreenMode.bat",
    "RecRoom_VR.bat",
    "RecRoom_VRMode.bat",
    "RecRoom_Data",
    "MonoBleedingEdge",
    "BepInEx",
    "dotnet",
    "winhttp.dll",
    "doorstop_config.ini",
    "changelog.txt",
];

/// Targeted cleanup function that deletes only Rec Room game client files and
/// directories, ensuring unrelated user files (like parent project folders)
/// are left completely untouched.
///
/// Returns `Ok(false)` — having deleted nothing — when the target directory
/// exists but holds no recognisable game files. That is the primary guard
/// against the "reinstall deletes parent folder" bug class, and the caller has
/// to know it fired: `uninstall_client` used to report plain success here,
/// clear the config, and leave the UI saying "not installed" over a client
/// still sitting on disk. `Ok(true)` means the directory was a game install
/// (or was already gone) and has been cleared.
fn safe_clear_client_dir(client_dir: &str) -> std::io::Result<bool> {
    let path = Path::new(client_dir);
    if !path.exists() {
        return Ok(true);
    }

    // An install this launcher recorded: remove exactly what it put there.
    // See [`INSTALL_MANIFEST`].
    if let Some(entries) = read_install_manifest(path) {
        for name in &entries {
            remove_entry(&path.join(name));
        }
        let _ = fs::remove_file(path.join(INCOMPLETE_MARKER));
        let _ = fs::remove_file(path.join(crate::verify::FILES_MANIFEST));
        let _ = fs::remove_file(path.join(INSTALL_MANIFEST));
        return Ok(true);
    }

    // Some client builds extract into a subfolder rather than directly into
    // the client dir, and that subfolder goes too — but only the one holding
    // the client this launcher would launch. Every subfolder that merely had
    // the game's files directly inside used to go, which in a shared folder is
    // somebody else's install: another launcher's copy of the game, or a
    // second revival client. Worked out before anything is deleted, since
    // removing the files at the top would point the search at one of those.
    let nested_client = nested_client(path);

    // Safety guard: only a folder that is itself a client, or holds one
    // directly, is cleared. This used to be a sentinel scan that passed
    // for a Rec Room anywhere up to four levels down. So a `D:\Games` that
    // holds a Steam library had its own `changelog.txt`, `BepInEx` or `dotnet`
    // deleted by the name list below.
    let top_is_client = dir_is_client_root(path);
    if !top_is_client && nested_client.is_none() {
        // The directory is not empty but has no game files — do not touch it.
        return Ok(false);
    }

    // Names as generic as `dotnet` or `changelog.txt` are only the client's
    // when the client is right here beside them.
    for file_name in CLIENT_FILES.iter().filter(|_| top_is_client) {
        let file_path = path.join(file_name);
        if file_path.exists() {
            if file_path.is_dir() {
                let _ = fs::remove_dir_all(&file_path);
            } else {
                let _ = fs::remove_file(&file_path);
            }
        }
    }

    // See `nested_client` above. Still only a folder that is itself the root
    // of a client: this once removed any subfolder with a game *somewhere*
    // beneath it, four levels deep, which is a Steam library holding the real
    // Rec Room. `find_game_exe` never steps through a link, so this is a real
    // folder inside the client dir.
    if let Some(sub) = nested_client {
        let _ = fs::remove_dir_all(&sub);
    }
    let _ = fs::remove_file(path.join(INCOMPLETE_MARKER));
    let _ = fs::remove_file(path.join(".radium-install-incomplete"));

    Ok(true)
}

/// The real Rec EOS base client through the install pipeline:
/// `RECEOS_BASE_ZIP=<zip> cargo test --lib -- --ignored the_receos_base_zip`.
#[cfg(test)]
mod receos_base_zip_tests {
    use super::*;

    #[test]
    #[ignore = "needs RECEOS_BASE_ZIP, a 3 GB file"]
    fn the_receos_base_zip_installs() {
        let zip = std::path::PathBuf::from(std::env::var("RECEOS_BASE_ZIP").expect("set RECEOS_BASE_ZIP"));
        assert!(digest_matches(&sha256_file(&zip).unwrap(), crate::receos::CLIENT_SHA256), "the pinned hash");
        let dir = std::env::temp_dir().join(format!("receos-base-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().to_string();
        extract_client_zip(&zip, &dir_s, &mut |_| {}).unwrap();
        let exe = crate::game::find_game_exe_for(Network::RecEos, &dir_s).expect("a game to launch");
        assert_eq!(Path::new(&exe), dir.join("RecRoom.exe"));
        for loader in ["version.dll", "doorstop_config.ini", "dotnet/coreclr.dll", "BepInEx/core/BepInEx.Unity.IL2CPP.dll", "UserData/RecEOS.json"] {
            assert!(dir.join(loader).is_file(), "{loader}");
        }
        assert!(!crate::receos::mod_installed(&dir_s), "the mod comes from the update server, not the zip");
        assert!(!dir.join("Recroom_Release.exe").exists());
        let record = read_install_manifest(&dir).unwrap();
        for name in ["UserLibs", "BepInEx", "UserData", "RecRoom.exe"] {
            assert!(record.iter().any(|e| e == name), "{name} recorded");
        }
        println!("installed into {}", dir.display());
    }
}

#[cfg(test)]
mod clear_tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("radium-clear-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        fs::write(path, b"stub").expect("file");
    }

    /// The case that used to delete a Steam library: the install folder was
    /// pointed at a parent folder, and the real Rec Room sits several levels
    /// down in it. Reinstalling or uninstalling must not touch that tree.
    #[test]
    fn a_game_nested_deep_in_a_sibling_folder_is_not_deleted() {
        let dir = temp_dir("steam");
        touch(&dir.join("RecRoom.exe"));
        let steam_game = dir.join("SteamLibrary/steamapps/common/Rec Room/Recroom_Release.exe");
        touch(&steam_game);
        touch(&dir.join("Photos/holiday.jpg"));

        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("RecRoom.exe").exists(), "the client itself goes");
        assert!(steam_game.exists(), "a game four levels down in another folder stays");
        assert!(dir.join("Photos/holiday.jpg").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// With no client in the folder itself, a Rec Room further down doesn't
    /// make the folder's own files the client's. Nothing is touched, not even
    /// the names on the old guess list.
    #[test]
    fn a_folder_with_a_game_only_deep_inside_is_left_alone() {
        let dir = temp_dir("deep-only");
        let steam_game = dir.join("SteamLibrary/steamapps/common/Rec Room/Recroom_Release.exe");
        touch(&steam_game);
        touch(&dir.join("changelog.txt"));
        touch(&dir.join("dotnet/host.dll"));
        touch(&dir.join("BepInEx/plugins/mod.dll"));

        assert!(!safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(steam_game.exists());
        assert!(dir.join("changelog.txt").exists());
        assert!(dir.join("dotnet/host.dll").exists());
        assert!(dir.join("BepInEx/plugins/mod.dll").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// With only a client one level down, that subfolder goes and the folder's
    /// own generic names stay.
    #[test]
    fn a_nested_client_takes_only_its_own_subfolder() {
        let dir = temp_dir("nested-only");
        touch(&dir.join("client-build/RecRoom.exe"));
        touch(&dir.join("changelog.txt"));

        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("client-build").exists());
        assert!(dir.join("changelog.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// An install into a folder that already has some of the archive's names
    /// doesn't record them. The uninstall leaves what was there before.
    #[test]
    fn names_already_in_a_non_client_folder_are_not_recorded() {
        let dir = temp_dir("preexisting");
        touch(&dir.join("BepInEx/plugins/their-mod.dll"));
        touch(&dir.join("MonoBleedingEdge/etc/config"));
        let archive = vec!["RecRoom.exe".to_string(), "BepInEx".into(), "MonoBleedingEdge".into(), "RecRoom_Data".into()];

        assert_eq!(
            recordable_entries(&dir, archive.clone(), false),
            vec!["RecRoom.exe".to_string(), "RecRoom_Data".into()]
        );
        // Over an old client, a leftover with the archive's name is the old
        // build's, and is recorded.
        assert_eq!(recordable_entries(&dir, archive.clone(), true), archive);

        // End to end: install, then uninstall.
        write_install_manifest(&dir, &recordable_entries(&dir, archive, false)).expect("manifest");
        touch(&dir.join("RecRoom.exe"));
        touch(&dir.join("RecRoom_Data/level0"));
        touch(&dir.join("BepInEx/core/BepInEx.dll"));
        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("RecRoom.exe").exists());
        assert!(!dir.join("RecRoom_Data").exists());
        assert!(dir.join("BepInEx/plugins/their-mod.dll").exists());
        assert!(dir.join("MonoBleedingEdge/etc/config").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// A client that extracted into a subfolder of its own is still cleared.
    #[test]
    fn a_client_nested_one_level_down_is_still_cleared() {
        let dir = temp_dir("nested");
        touch(&dir.join("client-build/RecRoom.exe"));
        touch(&dir.join("client-build/RecRoom_Data/level0"));

        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("client-build").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Only the subfolder holding the client this launcher launches goes. A
    /// second client beside it — another launcher's copy, the other network's
    /// folder in a shared parent — is not this install's to delete.
    #[test]
    fn a_second_client_beside_this_one_is_not_deleted() {
        let dir = temp_dir("sibling");
        touch(&dir.join("RecRoom.exe"));
        touch(&dir.join("RecRoom_Data/level0"));
        touch(&dir.join("client-vanilla/RecRoom.exe"));

        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("RecRoom.exe").exists(), "this client goes");
        assert!(!dir.join("RecRoom_Data").exists());
        assert!(dir.join("client-vanilla/RecRoom.exe").exists(), "the one beside it stays");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resume_is_only_trusted_for_a_file_of_the_same_size() {
        assert!(same_file_total(4096, Some(4096)));
        assert!(!same_file_total(4096, Some(8192)), "a rebuilt file at the same URL");
        // Nothing to compare against on one side or the other.
        assert!(same_file_total(0, Some(8192)));
        assert!(same_file_total(4096, None));
    }

    /// With a manifest, exactly the recorded entries go — including ones the
    /// old name list never knew — and everything else stays.
    #[test]
    fn a_recorded_install_removes_exactly_what_it_added() {
        let dir = temp_dir("manifest");
        touch(&dir.join("Recroom_Release.exe"));
        touch(&dir.join("Recroom_Release_Data/globalgamemanagers"));
        touch(&dir.join("some_new_runtime.dll"));
        touch(&dir.join("UnityPlayer.dll")); // not recorded: someone else's
        touch(&dir.join("notes.txt"));
        write_install_manifest(
            &dir,
            &["Recroom_Release.exe".into(), "Recroom_Release_Data".into(), "some_new_runtime.dll".into()],
        )
        .expect("manifest");

        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(!dir.join("Recroom_Release.exe").exists());
        assert!(!dir.join("Recroom_Release_Data").exists());
        assert!(!dir.join("some_new_runtime.dll").exists());
        assert!(dir.join("UnityPlayer.dll").exists(), "not in the manifest, not ours");
        assert!(dir.join("notes.txt").exists());
        assert!(!dir.join(INSTALL_MANIFEST).exists(), "the record goes with the install");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A damaged or hand-edited manifest can never name anything outside the
    /// client folder.
    #[test]
    fn manifest_lines_cannot_reach_outside_the_folder() {
        let root = temp_dir("escape");
        let dir = root.join("client");
        touch(&root.join("keep.txt"));
        touch(&dir.join("RecRoom.exe"));
        fs::write(
            dir.join(INSTALL_MANIFEST),
            "..\n../keep.txt\n..\\keep.txt\nC:\\Windows\n.\n\nRecRoom.exe\n",
        )
        .expect("manifest");

        assert_eq!(read_install_manifest(&dir), Some(vec!["RecRoom.exe".to_string()]));
        assert!(safe_clear_client_dir(&dir.to_string_lossy()).expect("clear"));
        assert!(root.join("keep.txt").exists());
        assert!(!dir.join("RecRoom.exe").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// The manifest is built from the archive itself: one entry per top-level
    /// name, and never the manifest's own name, so a hostile archive can't
    /// plant a record of its choosing.
    #[test]
    fn top_level_entries_come_from_the_archive() {
        use std::io::Cursor;
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            for name in [
                "Recroom_Release.exe",
                "Recroom_Release_Data/a.assets",
                "Recroom_Release_Data/b.assets",
                "recroom_release_data/c.assets",
                ".radium-install",
                ".RADIUM-INSTALL/x",
                "../escape.txt",
            ] {
                zip.start_file(name, opts).expect("entry");
                zip.write_all(b"x").expect("bytes");
            }
            zip.finish().expect("finish");
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(buf.into_inner())).expect("archive");
        assert_eq!(
            top_level_entries(&mut archive),
            vec!["Recroom_Release.exe".to_string(), "Recroom_Release_Data".to_string()]
        );
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::*;

    /// The known SHA-256 of the empty input, so the wiring is checked against a
    /// value that does not come from this code.
    const EMPTY_SHA256: &str =
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn hashing_a_file_and_hashing_bytes_agree() {
        let dir = std::env::temp_dir().join(format!("radium-hash-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("payload.bin");
        // Larger than the 1 MB read buffer, so the chunked loop is exercised
        // rather than a single read.
        let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &payload).expect("write");

        assert_eq!(sha256_file(&path).expect("hash"), sha256_of(&payload));

        fs::write(&path, b"").expect("write empty");
        assert_eq!(sha256_file(&path).expect("hash"), EMPTY_SHA256);
        assert_eq!(sha256_of(b""), EMPTY_SHA256);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_digest_matches_however_the_publisher_spelled_it() {
        // GitHub publishes `sha256:<hex>`; a hash pasted from certutil comes
        // back uppercase and padded with whitespace. Both name the same bytes.
        let actual = EMPTY_SHA256;
        assert!(digest_matches(actual, EMPTY_SHA256));
        assert!(digest_matches(actual, &format!("sha256:{}", EMPTY_SHA256)));
        assert!(digest_matches(actual, &EMPTY_SHA256.to_uppercase()));
        assert!(digest_matches(actual, &format!("  sha256:{}  ", EMPTY_SHA256)));

        // And a different file must not pass.
        assert!(!digest_matches(actual, &sha256_of(b"x")));
        assert!(!digest_matches(actual, ""));
    }

    #[test]
    fn the_pinned_client_hash_is_well_formed_if_it_is_set() {
        // A typo here would reject every download with a confusing mismatch,
        // so the shape is checked even while the pin is unset.
        if let Some(pin) = EXPECTED_CLIENT_SHA256 {
            assert_eq!(pin.len(), 64, "a SHA-256 is 64 hex characters");
            assert!(
                pin.chars().all(|c| c.is_ascii_hexdigit()),
                "the pin must be hex"
            );
            assert_eq!(pin, pin.to_lowercase(), "store the pin lowercase");
        }
    }
}

#[cfg(test)]
mod extraction_budget_tests {
    use super::*;

    #[test]
    fn the_budget_leaves_room_for_a_real_client() {
        // The client is a few gigabytes; a ceiling under that would reject
        // every legitimate download, which is a worse failure than the one this
        // guards against.
        const { assert!(MAX_EXTRACTED_BYTES >= 16 * 1024 * 1024 * 1024) };
        const { assert!(MAX_ENTRIES >= 100_000) };
    }

    #[test]
    fn a_drive_needs_the_bytes_plus_the_margin() {
        assert_eq!(space_short(1000, 1000 + SPACE_MARGIN), None);
        assert_eq!(space_short(1000, 999 + SPACE_MARGIN), Some(1));
        assert_eq!(space_short(0, 0), Some(SPACE_MARGIN));
        assert_eq!(space_short(u64::MAX, u64::MAX), None, "saturates rather than wrapping");
    }

    #[cfg(windows)]
    #[test]
    fn the_zip_and_the_game_are_counted_together_on_one_drive() {
        let data = Path::new(r"C:\Users\p\AppData\Roaming\com.receos.launcher");
        let same = Path::new(r"c:\Users\p\AppData\Roaming\com.receos.launcher\client-receos");
        let other = Path::new(r"D:\Games\RecEOS");
        assert_eq!(space_needed(data, 3, same, 6), vec![(data.to_path_buf(), 9)]);
        assert_eq!(
            space_needed(data, 3, other, 6),
            vec![(data.to_path_buf(), 3), (other.to_path_buf(), 6)]
        );
        assert_eq!(drive_name(other), "D:");
    }

    #[test]
    fn a_full_disk_is_told_apart_from_other_write_errors() {
        let full = std::io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 });
        assert!(is_disk_full(&full));
        assert!(write_error("the download", Path::new("x"), &full).starts_with("The disk is full"));
        assert!(!is_disk_full(&std::io::Error::from_raw_os_error(5)));
        assert!(write_error("the download", Path::new("x"), &std::io::Error::other("boom")).starts_with("Failed to write"));
    }

    #[test]
    fn a_folder_size_counts_its_files_all_the_way_down() {
        let dir = std::env::temp_dir().join(format!("receos-dirsize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("one"), [0u8; 10]).unwrap();
        fs::write(dir.join("a/b/two"), [0u8; 32]).unwrap();
        assert_eq!(dir_size(&dir), 42);
        assert_eq!(dir_size(&dir.join("missing")), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// What the space check counts as coming back is what clearing really
    /// removes, for each kind of install, and never the player's own files.
    #[test]
    fn only_what_clearing_removes_counts_as_coming_back() {
        let root = std::env::temp_dir().join(format!("receos-reclaim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let put = |path: std::path::PathBuf, size: usize| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![0u8; size]).unwrap();
        };

        // Recorded: its entries, not what else is in the folder.
        let recorded = root.join("recorded");
        put(recorded.join("RecRoom.exe"), 10);
        put(recorded.join("RecRoom_Data/level0"), 300);
        put(recorded.join("My videos/clip.mp4"), 5000);
        write_install_manifest(&recorded, &["RecRoom.exe".into(), "RecRoom_Data".into()]).unwrap();
        // No record, the client at the top.
        let top = root.join("top");
        put(top.join("Recroom_Release.exe"), 10);
        put(top.join("Recroom_Release_Data/level0"), 300);
        put(top.join("My videos/clip.mp4"), 5000);
        // No record, the client one folder down.
        let nested = root.join("nested");
        put(nested.join("Build/Recroom_Release.exe"), 10);
        put(nested.join("Build/Recroom_Release_Data/level0"), 300);
        put(nested.join("My videos/clip.mp4"), 5000);
        // Not an install at all.
        let other = root.join("other");
        put(other.join("My videos/clip.mp4"), 5000);

        for (dir, bytes) in [(&recorded, 310), (&top, 310), (&nested, 310), (&other, 0)] {
            assert_eq!(reclaimable_bytes(dir), bytes, "{}", dir.display());
            let _ = safe_clear_client_dir(&dir.to_string_lossy());
            assert_eq!(dir_size(dir), 5000, "what is left in {}", dir.display());
            assert_eq!(reclaimable_bytes(dir), 0);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The real drive's free space, asked of Windows: a need past it is
    /// refused, and claiming a file past it (as a pieced download does) fails
    /// at once with the error [`write_error`] puts into words.
    #[cfg(windows)]
    #[test]
    fn a_drive_without_the_room_is_refused_for_real() {
        const SLACK: u64 = 64 * 1024 * 1024 * 1024;
        let dir = std::env::temp_dir().join(format!("receos-full-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let free = free_space(&dir).expect("Windows says");

        assert!(check_space(&[(dir.clone(), 0)]).is_ok());
        let refused = check_space(&[(dir.clone(), free + SLACK)]).unwrap_err();
        assert!(refused.starts_with("Not enough disk space on "), "{refused}");

        let file = dir.join("claim");
        let e = fs::File::create(&file).and_then(|f| f.set_len(free + SLACK)).unwrap_err();
        assert!(write_error("the download", &dir, &e).starts_with("The disk is full"), "{e:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sizes_are_reported_in_units_a_person_reads() {
        assert_eq!(human_bytes(MAX_EXTRACTED_BYTES), "32.0 GB");
        assert_eq!(human_bytes(512 * 1024 * 1024), "512 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }
}

#[cfg(test)]
mod extraction_tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("radium-extract-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A zip of `entries`, stored rather than deflated so a test can find an
    /// entry's bytes in the file and damage them.
    fn build_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).expect("zip file"));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            zip.start_file(*name, options).expect("start entry");
            zip.write_all(data).expect("write entry");
        }
        zip.finish().expect("finish zip");
    }

    #[test]
    fn a_good_archive_is_extracted_and_recorded() {
        let root = temp_dir("good");
        let client = root.join("client");
        let zip_path = root.join("client.zip");
        build_zip(&zip_path, &[
            ("Recroom_Release.exe", b"exe"),
            ("Recroom_Release_Data/level0", b"data"),
        ]);

        let mut events = 0;
        extract_client_zip(&zip_path, &client.to_string_lossy(), &mut |_| events += 1)
            .expect("extracts");

        assert_eq!(fs::read(client.join("Recroom_Release_Data/level0")).expect("entry"), b"data");
        assert_eq!(
            read_install_manifest(&client).expect("manifest"),
            vec!["Recroom_Release.exe".to_string(), "Recroom_Release_Data".to_string()]
        );
        assert!(events > 0, "the last entry always reports progress");

        let _ = fs::remove_dir_all(&root);
    }

    /// The old install is gone by the time entries are written, so a run that
    /// fails partway must not leave half a client for the install check to
    /// find and report as installed. Only what the run wrote goes.
    #[test]
    fn a_failure_partway_removes_what_it_wrote_and_nothing_else() {
        let root = temp_dir("corrupt");
        let client = root.join("client");
        fs::create_dir_all(&client).expect("client dir");
        fs::write(client.join("notes.txt"), b"mine").expect("unrelated file");

        let zip_path = root.join("client.zip");
        build_zip(&zip_path, &[
            ("Recroom_Release.exe", b"exe"),
            ("Recroom_Release_Data/level0", b"SECOND-ENTRY-PAYLOAD"),
        ]);
        // Damage the second entry's bytes, so its checksum fails after the
        // first entry has already been written.
        let mut bytes = fs::read(&zip_path).expect("zip bytes");
        let at = bytes
            .windows(b"SECOND-ENTRY-PAYLOAD".len())
            .position(|w| w == b"SECOND-ENTRY-PAYLOAD")
            .expect("payload in the stored zip");
        bytes[at] ^= 0xFF;
        fs::write(&zip_path, &bytes).expect("rewrite zip");

        let result = extract_client_zip(&zip_path, &client.to_string_lossy(), &mut |_| {});

        assert!(result.is_err(), "a damaged entry fails the extraction");
        assert!(!client.join("Recroom_Release.exe").exists(), "the half-written client goes");
        assert!(!client.join("Recroom_Release_Data").exists());
        assert!(!client.join(INSTALL_MANIFEST).exists());
        assert!(!install_incomplete(&client.to_string_lossy()), "and so does its marker");
        assert!(client.join("notes.txt").exists(), "what was already there stays");

        let _ = fs::remove_dir_all(&root);
    }

    /// An install made under the old `.radium-*` names is read as before, and
    /// its files take the new names; where a new one already exists it wins.
    #[test]
    fn old_install_files_take_the_new_names() {
        let root = temp_dir("legacy-names");
        let client = root.join("client");
        fs::create_dir_all(&client).expect("dir");
        fs::write(client.join(".radium-install"), "Recroom_Release.exe\n").expect("old record");
        fs::write(client.join(".radium-install-incomplete"), b"").expect("old marker");
        fs::write(client.join(".radium-files"), b"old").expect("old list");
        fs::write(client.join(crate::verify::FILES_MANIFEST), b"new").expect("new list");

        assert_eq!(read_install_manifest(&client), Some(vec!["Recroom_Release.exe".to_string()]));
        assert!(install_incomplete(&client.to_string_lossy()));
        for old in [".radium-install", ".radium-install-incomplete", ".radium-files"] {
            assert!(!client.join(old).exists(), "{old} is gone");
        }
        assert!(client.join(INSTALL_MANIFEST).is_file());
        assert!(client.join(INCOMPLETE_MARKER).is_file());
        assert_eq!(fs::read(client.join(crate::verify::FILES_MANIFEST)).unwrap(), b"new");

        let _ = fs::remove_dir_all(&root);
    }

    /// An extraction cut off by the launcher closing never gets to clean up,
    /// so the folder says it is unfinished until something finishes or clears
    /// it — and the exe sitting in it is not taken for an install meanwhile.
    #[test]
    fn an_interrupted_extraction_is_marked_until_it_is_cleared() {
        let root = temp_dir("interrupted");
        let client = root.join("client");
        let zip_path = root.join("client.zip");
        build_zip(&zip_path, &[("Recroom_Release.exe", b"exe")]);

        // A finished one leaves no marker.
        extract_client_zip(&zip_path, &client.to_string_lossy(), &mut |_| {}).expect("extracts");
        assert!(!install_incomplete(&client.to_string_lossy()));

        // What a cut-off run leaves behind: the manifest, the marker and part
        // of the client.
        fs::write(client.join(INCOMPLETE_MARKER), b"").expect("marker");
        assert!(install_incomplete(&client.to_string_lossy()));

        // The next install (or an uninstall) clears it with everything else.
        assert!(safe_clear_client_dir(&client.to_string_lossy()).expect("clear"));
        assert!(!install_incomplete(&client.to_string_lossy()));
        assert!(!client.join("Recroom_Release.exe").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// An archive can't plant the marker (or the manifest) itself.
    #[test]
    fn the_launchers_own_files_are_not_taken_from_the_archive() {
        assert!(is_reserved_name(".radium-install"));
        assert!(is_reserved_name(".RADIUM-INSTALL-INCOMPLETE"));
        assert!(!is_reserved_name("Recroom_Release.exe"));
        assert!(!is_plain_name(INCOMPLETE_MARKER), "never listed in a manifest either");
    }

    #[test]
    fn the_start_of_a_content_range_is_read() {
        let headers = |value: &str| {
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(reqwest::header::CONTENT_RANGE, value.parse().expect("header"));
            h
        };
        assert_eq!(parse_content_range_start(&headers("bytes 1024-2047/4096")), Some(1024));
        assert_eq!(parse_content_range_start(&headers("bytes 0-99/100")), Some(0));
        assert_eq!(parse_content_range_total(&headers("bytes 0-99/100")), Some(100));
        // An unsatisfied-range answer names no start.
        assert_eq!(parse_content_range_start(&headers("bytes */4096")), None);
        assert_eq!(parse_content_range_start(&reqwest::header::HeaderMap::new()), None);
    }
}

#[cfg(test)]
mod install_dir_scope_tests {
    use super::*;

    #[test]
    fn drive_roots_and_system_folders_are_too_broad() {
        // Adding a Defender exclusion for any of these would switch off
        // real-time protection across most of the disk. The install folder is
        // picked in a folder dialog, so "C:\" is two clicks away.
        for dir in [
            "C:\\", "C:", "c:/", "D:\\",
            "C:\\Windows", "C:\\windows\\System32",
            "C:\\Program Files", "C:\\Program Files (x86)", "C:\\ProgramData",
            "C:\\Users", "C:\\Users\\Public",
            "C:\\Users\\Abdullah",          // a whole user profile
            "C:\\Downloads",                 // any top-level folder on a drive
            "",
        ] {
            assert!(
                is_overly_broad_dir(dir),
                "should have been rejected as too broad: {:?}",
                dir
            );
        }
    }

    #[test]
    fn real_install_folders_are_allowed() {
        for dir in [
            "C:\\Users\\Abdullah\\AppData\\Roaming\\com.radium.launcher\\client",
            "C:\\Users\\Abdullah\\AppData\\Roaming\\com.radium.launcher\\client-vanilla",
            "C:\\Games\\Radium\\client",
            "D:\\Program Files\\Radium\\client",
            "C:/Users/Abdullah/Documents/Radium",
        ] {
            assert!(
                !is_overly_broad_dir(dir),
                "should have been allowed: {:?}",
                dir
            );
        }
    }

    #[test]
    fn a_profiles_own_folders_are_too_broad() {
        for dir in [
            "C:\\Users\\Abdullah\\Downloads",
            "C:\\Users\\Abdullah\\Desktop\\",
            "c:/users/abdullah/documents",
            "C:\\Users\\Abdullah\\OneDrive",
            "C:\\Users\\Abdullah\\AppData\\Local",
            "C:\\Users\\Abdullah\\AppData\\Roaming",
            "C:\\Users\\Abdullah\\AppData\\Local\\Temp",
        ] {
            assert!(is_overly_broad_dir(dir), "should have been rejected as too broad: {:?}", dir);
        }
        // A dedicated folder inside one of them is still fine.
        assert!(!is_overly_broad_dir("C:\\Users\\Abdullah\\Downloads\\Radium"));
        assert!(!is_overly_broad_dir("C:\\Users\\Abdullah\\AppData\\Local\\Radium\\client"));
    }

    #[test]
    fn a_trailing_separator_does_not_smuggle_a_root_through() {
        assert!(is_overly_broad_dir("C:\\Windows\\"));
        assert!(is_overly_broad_dir("C:\\Users\\Abdullah\\"));
    }
}

#[cfg(test)]
mod update_check_tests {
    use super::*;

    const SAMPLE_PAGE: &str = r#"<div class="row"><div class="span4"><div class="well text-center download-card"><p><img src="/_image?href=%2F_astro%2Fplatform-windows.png" alt loading="lazy" decoding="async" width="72" height="72"></p><h3>Windows</h3><p>0.9.2</p><p><a href="https://cdn.recroom.baby/builds/0.9.2/windows.zip" class="btn btn-primary" data-download-platform="windows" aria-label="Download for Windows">Download</a></p></div></div><div class="span4"><div class="well text-center download-card"><p><img src="/_image?href=%2F_astro%2Fplatform-linux.png"></p><h3>Linux</h3><p>0.9.0</p><p><a href="https://cdn.recroom.baby/builds/0.9.0/linux.zip" class="btn btn-primary" data-download-platform="linux" aria-label="Download for Linux">Download</a></p></div></div></div><section class="download-patch-notes"><div class="well patch-note"><h3>0.9.2</h3><p class="muted">6/30/2026</p><ul><li>Backported &#39;3D Charades&#39;</li><li>Added Push to Talk setting</li></ul></div><div class="well patch-note"><h3>0.9.1</h3><p class="muted">6/29/2026</p><ul><li>Fixed a bug related to players showing up naked</li></ul></div><div class="well patch-note"><h3>0.9.0</h3><p class="muted">6/28/2026</p><ul><li>Initial release</li></ul></div></section>"#;

    #[test]
    fn test_extract_windows_card() {
        let (version, url) = extract_windows_card(SAMPLE_PAGE).expect("windows card should parse");
        assert_eq!(version, "0.9.2");
        assert_eq!(url, "https://cdn.recroom.baby/builds/0.9.2/windows.zip");
    }

    #[test]
    fn test_extract_patch_notes() {
        let notes = extract_patch_notes(SAMPLE_PAGE);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0]["version"], "0.9.2");
        assert_eq!(notes[0]["date"], "6/30/2026");
        assert_eq!(notes[0]["notes"][0], "Backported '3D Charades'");
        assert_eq!(notes[1]["version"], "0.9.1");
        assert_eq!(notes[2]["version"], "0.9.0");
    }

    #[test]
    fn a_stella_client_from_another_zip_is_outdated() {
        let now = "\"cf825c12c9596f64824eb43b89078b8b-113\"";
        assert!(!stella_client_outdated(now, now), "just installed: no update offered");
        assert!(!stella_client_outdated(now, &format!("W/{now}")), "a weak form is the same file");
        assert!(stella_client_outdated("\"0123-9\"", now), "a newer zip");
        assert!(stella_client_outdated("", now), "installed from the old address, which sent no ETag");
    }

    /// The live server gives the build's ETag to the launcher's own request.
    /// `cargo test -- --ignored the_live_stella_client_has_an_etag`.
    #[tokio::test]
    #[ignore = "network"]
    async fn the_live_stella_client_has_an_etag() {
        let agent = download_user_agent(Network::Stella);
        let etag = fetch_remote_etag(crate::stella::CLIENT_URL, agent).await.expect("an ETag");
        assert!(!stella_client_outdated(&etag, &etag));
        assert!(stella_client_outdated("", &etag));
        // Refused without the game's User-Agent: no answer, not "outdated".
        assert_eq!(fetch_remote_etag(crate::stella::CLIENT_URL, "x").await, None);
    }

    #[test]
    fn test_version_gt() {
        assert!(version_gt("0.9.2", "0.9.1"));
        assert!(version_gt("0.10.0", "0.9.9"));
        assert!(version_gt("1.0.0", "0.9.9"));
        assert!(!version_gt("0.9.1", "0.9.1"));
        assert!(!version_gt("0.9.0", "0.9.2"));
        // 'v'-prefixed tags, as used by updater::check_for_update for launcher releases.
        assert!(version_gt("v1.1.0", "v1.0.0"));
        assert!(version_gt("v2.0.0", "1.9.9"));
        assert!(!version_gt("v1.0.0", "v1.0.0"));
        assert!(!version_gt("v1.0.0", "v1.0.1"));
    }

    #[test]
    fn a_pre_release_sorts_below_the_release_it_precedes() {
        // The bug this replaced: "4.1.0-beta" parsed as [4, 1, 0] and compared
        // exactly equal to "4.1.0", so neither side was ever offered the other.
        assert!(version_gt("4.1.0", "4.1.0-beta"));
        assert!(!version_gt("4.1.0-beta", "4.1.0"));
        assert!(version_gt("v4.1.0", "v4.1.0-rc1"));

        // A pre-release still beats an older release outright.
        assert!(version_gt("4.1.0-beta", "4.0.0"));
        assert!(!version_gt("4.0.0", "4.1.0-beta"));

        // Between two pre-releases of the same version, the suffix decides.
        assert!(version_gt("4.1.0-rc2", "4.1.0-rc1"));
        assert!(version_gt("4.1.0-beta", "4.1.0-alpha"));
        assert!(!version_gt("4.1.0-rc1", "4.1.0-rc1"));

        // Build metadata takes no part in the ordering, as semver says.
        assert!(!version_gt("4.1.0+build8", "4.1.0+build7"));
        assert!(!version_gt("4.1.0+build7", "4.1.0"));
        assert!(!version_gt("4.1.0", "4.1.0+build7"));
        assert!(version_gt("4.1.1+build1", "4.1.0+build9"));
    }

    #[test]
    fn test_unescape_html_decimal_apostrophe() {
        assert_eq!(unescape_html("&#39;3D Charades&#39; &amp; more"), "'3D Charades' & more");
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_RANGES};
    use reqwest::StatusCode;

    #[test]
    fn receos_resume_identity_follows_the_build_across_hosts() {
        assert_eq!(
            resume_key(Network::RecEos, crate::receos::CLIENT_URL),
            resume_key(Network::RecEos, "https://old-host.example/client.zip")
        );
        assert_eq!(
            resume_key(Network::RecEos, crate::receos::CLIENT_URL),
            format!("receos:{}", crate::receos::CLIENT_SHA256)
        );
        assert_ne!(
            resume_key(Network::Radium, "https://host.example/old.zip"),
            resume_key(Network::Radium, "https://host.example/new.zip")
        );
    }

    fn headers(accept_ranges: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(v) = accept_ranges {
            h.insert(ACCEPT_RANGES, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn a_server_that_can_continue_is_told_apart_from_one_that_cannot() {
        // Stella: a plain 200, chunked, nothing said about ranges.
        assert!(!accepts_ranges(StatusCode::OK, &headers(None)));
        assert!(!accepts_ranges(StatusCode::OK, &headers(Some("none"))));
        assert!(accepts_ranges(StatusCode::OK, &headers(Some("bytes"))));
        assert!(accepts_ranges(StatusCode::OK, &headers(Some("Bytes"))));
        // A range already honoured is proof enough.
        assert!(accepts_ranges(StatusCode::PARTIAL_CONTENT, &headers(None)));
    }

    #[test]
    fn a_partial_records_whether_it_can_be_continued() {
        let dir = std::env::temp_dir().join(format!("radium-resume-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.zip.part.meta");
        write_part_meta(&path, &PartMeta { url: "https://x/c.zip".into(), etag: String::new(), total: 0, resumable: false, pieces: vec![] });
        assert!(!read_part_meta(&path).unwrap().resumable);
        // One written before this was recorded: resumable if the server said
        // anything to check a continued file against (a length or an ETag)...
        fs::write(&path, r#"{"url":"https://x/c.zip","etag":"","total":5}"#).unwrap();
        assert!(read_part_meta(&path).unwrap().resumable);
        fs::write(&path, r#"{"url":"https://x/c.zip","etag":"\"abc\"","total":0}"#).unwrap();
        assert!(read_part_meta(&path).unwrap().resumable);
        // ...and not if it said neither, as Stella's doesn't.
        fs::write(&path, r#"{"url":"https://x/c.zip","etag":"","total":0}"#).unwrap();
        assert!(!read_part_meta(&path).unwrap().resumable);
        // A pieced download's progress survives the round trip.
        let pieces = vec![
            crate::parallel_download::Piece { pos: 7, end: 10 },
            crate::parallel_download::Piece { pos: 20, end: 20 },
        ];
        write_part_meta(&path, &PartMeta { url: "https://x/c.zip".into(), etag: "\"e\"".into(), total: 20, resumable: true, pieces: pieces.clone() });
        assert_eq!(read_part_meta(&path).unwrap().pieces, pieces);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod vanilla_install_tests {
    use super::*;

    #[test]
    fn only_vanillas_api_over_https_is_accepted() {
        assert!(is_vanilla_api_url(
            "https://api.vanillarec.net/launcher/cdn/l/Vanilla%20Launcher_1.0.17_x64_en-US.msi"
        ));
        for bad in [
            "http://api.vanillarec.net/launcher/cdn/l/x.msi",
            "https://api.vanillarec.net:8443/launcher/cdn/l/x.msi",
            "https://evil@api.vanillarec.net/launcher/cdn/l/x.msi",
            "https://vanillarec.net/launcher/cdn/l/x.msi",
            "https://api.vanillarec.net.evil.example/launcher/cdn/l/x.msi",
            "not a url",
        ] {
            assert!(!is_vanilla_api_url(bad), "{bad} should be refused");
        }
    }

    /// Confirms the live installer the manifest names verifies against Vanilla's
    /// update key — i.e. requiring the signature won't reject a legit install.
    /// Downloads ~106 MB, so it's manual:
    /// `cargo test -- --ignored the_live_installer`
    #[tokio::test]
    #[ignore = "downloads the real ~106MB Vanilla installer; run manually"]
    async fn the_live_installer_verifies_against_its_signature() {
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .unwrap();
        let manifest: Value = client
            .get(VANILLA_MANIFEST_URL)
            .header("User-Agent", "RecEOS-Launcher")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let plat = &manifest["platforms"]["windows-x86_64"];
        let url = plat["url"].as_str().expect("installer url");
        let sig = plat["signature"].as_str().expect("installer signature");
        assert!(is_vanilla_api_url(url), "manifest url must be Vanilla's api");
        let bytes = client.get(url).send().await.unwrap().bytes().await.unwrap();
        verify_vanilla_signature(&bytes, sig)
            .expect("the live installer should verify against Vanilla's update key");
    }
}
