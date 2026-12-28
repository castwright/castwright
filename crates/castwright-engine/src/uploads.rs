// SPDX-License-Identifier: AGPL-3.0-or-later
//! Uploading the recording after a stream (#858): the engine side of
//! [`castwright_api::uploads`]. The queue, the never-while-live rule and the templates are
//! the API's and [`castwright_core::uploads`]'; this is the three sites' upload calls and
//! the SoundCloud and Mixcloud sign-ins.
//!
//! **YouTube**: `videos.insert` as a resumable upload, with the stored YouTube sign-in. Its
//! scope (`youtube`) already allows uploads, so nobody signs in again. Starting an upload
//! costs [`YOUTUBE_UPLOAD_COST`] quota units, counted in the engine's ledger; it waits (an
//! hour at a time) while that would take the day past the 90 % cut the chat reader keeps for
//! going live and ending. The session URI is kept with the job, so an upload stopped by going
//! live, a restart or a dropped connection carries on from the byte YouTube says it has.
//! Uploads from a Google Cloud project YouTube hasn't audited stay private whatever the
//! config says: that's Google's rule.
//!
//! **SoundCloud**: `POST https://api.soundcloud.com/tracks`, multipart (`track[title]`,
//! `track[description]`, `track[sharing]`, `track[tag_list]`, `track[asset_data]`), with
//! `Authorization: OAuth <token>`. Sign in once with `castwright-engine soundcloud-login`:
//! OAuth 2.1 with PKCE through a loopback redirect (`http://127.0.0.1:8977/callback` unless
//! a port is given), which must be registered on the SoundCloud app. Access tokens last about
//! an hour; the refresh token is single-use, so each refresh stores the new pair at once.
//!
//! **Mixcloud**: `POST https://upload-api.mixcloud.com/`, multipart (`mp3`, `name`,
//! `description`, `tags-N-tag`, `sections-N-artist` / `-song` / `-chapter` /
//! `-start_time`, `unlisted`), with `Authorization: Bearer <token>`. Sign in once with
//! `castwright-engine mixcloud-login` (PKCE, the same loopback redirect). Mixcloud's tokens
//! don't expire. The file goes in the `mp3` field as M4A: Mixcloud's docs call it "the audio
//! file" and don't list formats.
//!
//! SoundCloud and Mixcloud have no resumable upload: a stopped one starts again.
//!
//! Sign-ins live in the keyring under the sign-in service (`castwright`, or
//! `CASTWRIGHT_KEYRING_SERVICE`): `soundcloud` and `mixcloud`, each the client id, its
//! secret and the tokens. `CASTWRIGHT_PLATFORMS=off` leaves them unread. No token or session
//! URI is ever logged.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use castwright_core::uploads::{
    Control, Cut, Job, Privacy, Section, Site, UploadError, Uploaded, YOUTUBE_UPLOAD_COST,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::youtube;

/// YouTube's upload host.
pub const YOUTUBE_UPLOAD: &str = "https://www.googleapis.com/upload/youtube/v3";
pub const SOUNDCLOUD_API: &str = "https://api.soundcloud.com";
pub const SOUNDCLOUD_AUTH: &str = "https://secure.soundcloud.com/authorize";
pub const SOUNDCLOUD_TOKEN: &str = "https://secure.soundcloud.com/oauth/token";
pub const MIXCLOUD_UPLOAD: &str = "https://upload-api.mixcloud.com/";
pub const MIXCLOUD_AUTH: &str = "https://www.mixcloud.com/oauth/authorize/";
pub const MIXCLOUD_TOKEN: &str = "https://www.mixcloud.com/oauth/access_token/";
/// The keyring accounts the sign-ins live under.
pub const SOUNDCLOUD_ACCOUNT: &str = "soundcloud";
pub const MIXCLOUD_ACCOUNT: &str = "mixcloud";
/// The loopback port sign-ins redirect to unless told otherwise.
pub const LOGIN_PORT: u16 = 8977;
/// How much of a YouTube upload goes per request: a multiple of 256 KiB, as YouTube wants.
pub const CHUNK: u64 = 8 * 1024 * 1024;
/// How many times a chunk that failed for a passing reason is tried again within one run.
const CHUNK_TRIES: u32 = 3;
/// How long one request may take: a chunk on a slow uplink, or a whole SoundCloud upload.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6 * 3600);
/// A SoundCloud access token is refreshed this long before it lapses.
const REFRESH_EARLY_MS: u64 = 5 * 60 * 1000;

// ---------- sign-ins ----------

/// A SoundCloud sign-in. `Debug` never shows a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundCloud {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub refresh_token: String,
    /// When the access token lapses, ms since the Unix epoch.
    pub expires_ms: u64,
    pub redirect_uri: String,
}

impl std::fmt::Debug for SoundCloud {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundCloud")
            .field("client_id", &self.client_id)
            .field("expires_ms", &self.expires_ms)
            .finish_non_exhaustive()
    }
}

/// A Mixcloud sign-in. `Debug` never shows a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mixcloud {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
}

impl std::fmt::Debug for Mixcloud {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mixcloud")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

/// Reads a sign-in: `Ok(None)` when there's none.
pub type Load<T> = Arc<dyn Fn() -> Result<Option<T>, String> + Send + Sync>;
/// Keeps a sign-in.
pub type Save<T> = Arc<dyn Fn(&T) -> Result<(), String> + Send + Sync>;

/// Reads and keeps one site's sign-in: the keyring in the engine, memory in tests.
pub struct Keep<T> {
    pub load: Load<T>,
    pub save: Save<T>,
}

impl<T> Clone for Keep<T> {
    fn clone(&self) -> Self {
        Self {
            load: self.load.clone(),
            save: self.save.clone(),
        }
    }
}

impl<T: Serialize + for<'de> Deserialize<'de> + 'static> Keep<T> {
    /// The keyring's `account` under the sign-in service.
    pub fn keyring(account: &'static str) -> Self {
        Self {
            load: Arc::new(move || {
                let Some(raw) = crate::secrets::load_sign_in(account)? else {
                    return Ok(None);
                };
                serde_json::from_str(&raw).map(Some).map_err(|_| {
                    format!("the stored {account} sign-in is unreadable: sign in again")
                })
            }),
            save: Arc::new(move |v| {
                crate::secrets::store_sign_in(
                    account,
                    &serde_json::to_string(v).map_err(|e| e.to_string())?,
                )
            }),
        }
    }
}

// ---------- the sites ----------

/// Where the sites answer. Tests point these at local stand-ins.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub youtube_upload: String,
    pub soundcloud_api: String,
    pub soundcloud_token: String,
    pub mixcloud_upload: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            youtube_upload: YOUTUBE_UPLOAD.into(),
            soundcloud_api: SOUNDCLOUD_API.into(),
            soundcloud_token: SOUNDCLOUD_TOKEN.into(),
            mixcloud_upload: MIXCLOUD_UPLOAD.into(),
        }
    }
}

/// Signs in to YouTube for an upload: the stored sign-in in the engine.
pub type YouTubeConnect = Arc<dyn Fn() -> Result<youtube::Api, String> + Send + Sync>;

/// The three sites' uploads.
#[derive(Clone)]
pub struct Sites {
    pub endpoints: Endpoints,
    pub youtube: YouTubeConnect,
    pub soundcloud: Keep<SoundCloud>,
    pub mixcloud: Keep<Mixcloud>,
    /// YouTube's chunk size; tests make it small.
    pub chunk: u64,
}

impl Sites {
    /// The real sites, with the keyring's sign-ins.
    pub fn new() -> Self {
        Self {
            endpoints: Endpoints::default(),
            youtube: Arc::new(youtube::Api::connect),
            soundcloud: Keep::keyring(SOUNDCLOUD_ACCOUNT),
            mixcloud: Keep::keyring(MIXCLOUD_ACCOUNT),
            chunk: CHUNK,
        }
    }

    /// Uploads `file` as `job` says. Blocks.
    pub fn upload(
        &self,
        job: &Job,
        file: &Path,
        ctl: &dyn Control,
    ) -> Result<Uploaded, UploadError> {
        match job.destination.site {
            Site::Youtube => self.youtube(job, file, ctl),
            Site::Soundcloud => self.soundcloud(job, file, ctl),
            Site::Mixcloud => self.mixcloud(job, file, ctl),
        }
    }
}

impl Default for Sites {
    fn default() -> Self {
        Self::new()
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(REQUEST_TIMEOUT))
        // Once the body is sent, an answer that takes this long isn't coming.
        .timeout_recv_response(Some(Duration::from_secs(600)))
        .http_status_as_error(false)
        // YouTube's "308 Resume Incomplete" isn't a redirect: it has no Location.
        .max_redirects(0)
        .build()
        .into()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

type Response = ureq::http::Response<ureq::Body>;

/// A response's status, headers we need and JSON body.
struct Answer {
    status: u16,
    location: Option<String>,
    range: Option<String>,
    retry_after: Option<Duration>,
    body: Value,
}

fn answer(mut r: Response) -> Answer {
    let header = |r: &Response, k: &str| {
        r.headers()
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let location = header(&r, "location");
    let range = header(&r, "range");
    let retry_after = header(&r, "retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let status = r.status().as_u16();
    let text = r.body_mut().read_to_string().unwrap_or_default();
    Answer {
        status,
        location,
        range,
        retry_after,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
    }
}

/// The site's own words for a failed answer, never more than a line.
fn message(site: &str, a: &Answer) -> String {
    let b = &a.body;
    let said = b["error"]["message"]
        .as_str()
        .or_else(|| b["error"].as_str())
        .or_else(|| b["error_description"].as_str())
        .or_else(|| b["message"].as_str())
        .or_else(|| b["errors"][0]["error_message"].as_str());
    match said {
        Some(m) => format!(
            "{site}: {} (HTTP {})",
            m.lines().next().unwrap_or(m),
            a.status
        ),
        None => format!("{site}: HTTP {}", a.status),
    }
}

/// What a failed answer means for the job: 5xx and 429 pass, the rest need a person.
fn failure(site: &str, a: &Answer) -> UploadError {
    let m = message(site, a);
    if a.status >= 500 || a.status == 429 || a.status == 408 {
        UploadError::Retry {
            message: m,
            after: a.retry_after,
        }
    } else {
        UploadError::Fatal(m)
    }
}

/// A request that didn't get an answer: stopped, or the network.
fn no_answer(site: &str, e: &ureq::Error, ctl: &dyn Control) -> UploadError {
    if ctl.stopped() {
        return UploadError::Stopped;
    }
    UploadError::Retry {
        message: format!("{site}: {e}"),
        after: None,
    }
}

/// Reads a body for an upload: tells `progress` how much of the file has gone, and gives up
/// once `stop` says, so a request stops mid-body rather than at its end.
struct Feed<'a, R> {
    inner: R,
    ctl: &'a dyn Control,
    /// Bytes of the file sent before this body, and the file's size.
    base: u64,
    total: u64,
    /// Bytes at the body's start that aren't the file (a form's head).
    skip: u64,
    /// Of the file, how many bytes this body carries.
    len: u64,
    read: u64,
    told: u64,
}

impl<'a, R> Feed<'a, R> {
    fn new(inner: R, ctl: &'a dyn Control, base: u64, total: u64, skip: u64, len: u64) -> Self {
        Self {
            inner,
            ctl,
            base,
            total,
            skip,
            len,
            read: 0,
            told: 0,
        }
    }
}

impl<R: Read> Read for Feed<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ctl.stopped() {
            return Err(std::io::Error::other("stopped"));
        }
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        let sent = self.read.saturating_sub(self.skip).min(self.len);
        if sent - self.told >= 256 * 1024 || (sent == self.len && sent > self.told) {
            self.told = sent;
            self.ctl.progress(self.base + sent, self.total);
        }
        Ok(n)
    }
}

/// A file part's bytes from `offset`, at most `len`.
fn file_from(path: &Path, offset: u64, len: u64) -> std::io::Result<std::io::Take<std::fs::File>> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path)?;
    f.seek(std::io::SeekFrom::Start(offset))?;
    Ok(f.take(len))
}

/// A `multipart/form-data` body: the text fields, then one file, built around the file so
/// its length is known up front and the file is read as it's sent.
pub struct Multipart {
    pub boundary: String,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
}

impl Multipart {
    pub fn new(
        fields: &[(String, String)],
        file_field: &str,
        file_name: &str,
        content_type: &str,
    ) -> Self {
        let boundary = format!(
            "castwright-{}",
            youtube::random(12)
                .map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>())
                .unwrap_or_else(|_| now_ms().to_string())
        );
        let quote = |s: &str| s.replace(['"', '\r', '\n'], "_");
        let mut head = Vec::new();
        for (k, v) in fields {
            head.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{v}\r\n",
                    quote(k)
                )
                .as_bytes(),
            );
        }
        head.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {content_type}\r\n\r\n",
                quote(file_field),
                quote(file_name)
            )
            .as_bytes(),
        );
        let tail = format!("\r\n--{boundary}--\r\n").into_bytes();
        Self {
            boundary,
            head,
            tail,
        }
    }

    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    /// Sends the body with `file` in it as a POST to `url`, with `auth` as the
    /// `Authorization` header.
    fn post(
        &self,
        agent: &ureq::Agent,
        url: &str,
        auth: &str,
        file: &Path,
        ctl: &dyn Control,
    ) -> Result<Response, UploadError> {
        let file_len = std::fs::metadata(file)
            .map_err(|e| UploadError::Fatal(format!("{}: {e}", file.display())))?
            .len();
        let total = self.head.len() as u64 + file_len + self.tail.len() as u64;
        let f = std::fs::File::open(file)
            .map_err(|e| UploadError::Fatal(format!("{}: {e}", file.display())))?;
        let mut feed = Feed::new(
            std::io::Cursor::new(self.head.clone())
                .chain(f)
                .chain(std::io::Cursor::new(self.tail.clone())),
            ctl,
            0,
            file_len,
            self.head.len() as u64,
            file_len,
        );
        agent
            .post(url)
            .header("Authorization", auth)
            .header("Content-Type", self.content_type())
            .header("Content-Length", total.to_string())
            .send(ureq::SendBody::from_reader(&mut feed))
            .map_err(|e| no_answer("upload", &e, ctl))
    }
}

fn content_type(file: &Path) -> &'static str {
    match file.extension().and_then(|e| e.to_str()) {
        Some("m4a") => "audio/mp4",
        Some("mkv") => "video/x-matroska",
        Some("mp4") => "video/mp4",
        Some("flac") => "audio/flac",
        Some("mp3") => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

// ---------- YouTube ----------

/// YouTube's `Range: bytes=0-N` → the next byte it wants, N + 1.
fn next_byte(range: Option<&str>) -> u64 {
    range
        .and_then(|r| r.trim().strip_prefix("bytes="))
        .and_then(|r| r.split_once('-'))
        .and_then(|(_, end)| end.trim().parse::<u64>().ok())
        .map_or(0, |end| end + 1)
}

/// What YouTube's quota refusal looks like.
fn quota_refusal(a: &Answer) -> bool {
    a.status == 403
        && a.body["error"]["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| {
                matches!(
                    e["reason"].as_str(),
                    Some("quotaExceeded" | "dailyLimitExceeded" | "rateLimitExceeded")
                )
            })
}

fn video_done(a: &Answer) -> Result<Uploaded, UploadError> {
    let id = a.body["id"]
        .as_str()
        .ok_or_else(|| UploadError::Fatal("YouTube: the upload ended without a video id".into()))?;
    Ok(Uploaded {
        id: id.to_string(),
        url: Some(format!("https://youtu.be/{id}")),
    })
}

/// The video's snippet and status for `videos.insert`.
pub fn youtube_resource(job: &Job) -> Value {
    json!({
        "snippet": {
            "title": job.meta.title,
            "description": job.meta.description,
            "tags": job.meta.tags,
        },
        "status": {
            "privacyStatus": job.destination.privacy.name(),
            "selfDeclaredMadeForKids": false,
        },
    })
}

/// Where a resumable upload stands, from asking YouTube.
enum Standing {
    /// It has this many bytes.
    At(u64),
    Done(Uploaded),
    /// The session is gone (a week old, or refused): start a new one.
    Gone,
}

impl Sites {
    fn youtube(&self, job: &Job, file: &Path, ctl: &dyn Control) -> Result<Uploaded, UploadError> {
        let api = (self.youtube)().map_err(|e| UploadError::Fatal(format!("YouTube: {e}")))?;
        let total = std::fs::metadata(file)
            .map_err(|e| UploadError::Fatal(format!("{}: {e}", file.display())))?
            .len();
        let agent = agent();
        let mut session = job.resume.clone();
        let mut offset = 0;
        if let Some(uri) = &session {
            match self.youtube_standing(&api, &agent, uri, total, ctl)? {
                Standing::Done(u) => return Ok(u),
                Standing::At(n) => offset = n,
                Standing::Gone => {
                    ctl.resume_at(None);
                    session = None;
                }
            }
        }
        let uri = match session {
            Some(u) => u,
            None => {
                let u = self.youtube_session(&api, &agent, job, file, total, ctl)?;
                ctl.resume_at(Some(&u));
                u
            }
        };
        ctl.progress(offset, total);
        let mut tries = 0;
        loop {
            if ctl.stopped() {
                return Err(UploadError::Stopped);
            }
            let len = self.chunk.min(total - offset);
            let r = api.authorized(|auth| {
                let body = file_from(file, offset, len).map_err(ureq::Error::Io)?;
                let mut feed = Feed::new(body, ctl, offset, total, 0, len);
                let range = if len == 0 {
                    format!("bytes */{total}")
                } else {
                    format!("bytes {offset}-{}/{total}", offset + len - 1)
                };
                agent
                    .put(&uri)
                    .header("Authorization", auth)
                    .header("Content-Length", len.to_string())
                    .header("Content-Range", range)
                    .send(ureq::SendBody::from_reader(&mut feed))
            });
            let a = match r {
                Ok(r) => answer(r),
                Err(e) => {
                    let err = no_answer("YouTube", &e, ctl);
                    if matches!(err, UploadError::Stopped) {
                        return Err(err);
                    }
                    // Ask where it got to, and carry on from there.
                    tries += 1;
                    if tries > CHUNK_TRIES {
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(250 * u64::from(tries)));
                    match self.youtube_standing(&api, &agent, &uri, total, ctl)? {
                        Standing::Done(u) => return Ok(u),
                        Standing::At(n) => offset = n,
                        Standing::Gone => {
                            ctl.resume_at(None);
                            return Err(UploadError::Retry {
                                message: "YouTube dropped the upload session; starting again"
                                    .into(),
                                after: None,
                            });
                        }
                    }
                    continue;
                }
            };
            match a.status {
                200 | 201 => {
                    ctl.progress(total, total);
                    return video_done(&a);
                }
                308 => {
                    let next = next_byte(a.range.as_deref());
                    // Never backwards past what it said before by more than this chunk.
                    offset = next.min(total);
                    tries = 0;
                    ctl.progress(offset, total);
                }
                404 | 410 => {
                    ctl.resume_at(None);
                    return Err(UploadError::Retry {
                        message: "YouTube dropped the upload session; starting again".into(),
                        after: None,
                    });
                }
                s if s >= 500 => {
                    tries += 1;
                    if tries > CHUNK_TRIES {
                        return Err(failure("YouTube", &a));
                    }
                    std::thread::sleep(Duration::from_millis(250 * u64::from(tries)));
                    match self.youtube_standing(&api, &agent, &uri, total, ctl)? {
                        Standing::Done(u) => return Ok(u),
                        Standing::At(n) => offset = n,
                        Standing::Gone => {
                            ctl.resume_at(None);
                            return Err(failure("YouTube", &a));
                        }
                    }
                }
                _ => return Err(failure("YouTube", &a)),
            }
        }
    }

    /// Starts a resumable upload: the video's metadata, and back comes the session URI.
    fn youtube_session(
        &self,
        api: &youtube::Api,
        agent: &ureq::Agent,
        job: &Job,
        file: &Path,
        total: u64,
        ctl: &dyn Control,
    ) -> Result<String, UploadError> {
        if !api.quota_allows(YOUTUBE_UPLOAD_COST) {
            return Err(UploadError::Quota(format!(
                "YouTube's quota for today hasn't the {YOUTUBE_UPLOAD_COST} units an upload takes and still leave the next stream its share; trying again later"
            )));
        }
        let url = format!(
            "{}/videos?uploadType=resumable&part=snippet,status",
            self.endpoints.youtube_upload.trim_end_matches('/')
        );
        let body = youtube_resource(job).to_string();
        let r = api.authorized(|auth| {
            agent
                .post(&url)
                .header("Authorization", auth)
                .header("Content-Type", "application/json; charset=UTF-8")
                .header("X-Upload-Content-Length", total.to_string())
                .header("X-Upload-Content-Type", content_type(file))
                .send(body.as_bytes())
        });
        let a = answer(r.map_err(|e| no_answer("YouTube", &e, ctl))?);
        if (200..300).contains(&a.status) {
            api.charge_units(YOUTUBE_UPLOAD_COST);
            return a.location.ok_or_else(|| UploadError::Retry {
                message: "YouTube started an upload but gave no session URI".into(),
                after: None,
            });
        }
        if quota_refusal(&a) {
            return Err(UploadError::Quota(message("YouTube", &a)));
        }
        if a.status == 401 {
            return Err(UploadError::Fatal(format!(
                "{} — sign in to YouTube again",
                message("YouTube", &a)
            )));
        }
        Err(failure("YouTube", &a))
    }

    /// Asks YouTube how much of the upload at `uri` it has.
    fn youtube_standing(
        &self,
        api: &youtube::Api,
        agent: &ureq::Agent,
        uri: &str,
        total: u64,
        ctl: &dyn Control,
    ) -> Result<Standing, UploadError> {
        let r = api.authorized(|auth| {
            agent
                .put(uri)
                .header("Authorization", auth)
                .header("Content-Length", "0")
                .header("Content-Range", format!("bytes */{total}"))
                .send_empty()
        });
        let a = answer(r.map_err(|e| no_answer("YouTube", &e, ctl))?);
        match a.status {
            200 | 201 => video_done(&a).map(Standing::Done),
            308 => Ok(Standing::At(next_byte(a.range.as_deref()).min(total))),
            404 | 410 => Ok(Standing::Gone),
            _ => Err(failure("YouTube", &a)),
        }
    }
}

// ---------- SoundCloud ----------

/// SoundCloud's `tag_list`: space-separated, a tag with a space in double quotes.
pub fn soundcloud_tags(tags: &[String]) -> String {
    tags.iter()
        .map(|t| t.replace('"', ""))
        .map(|t| {
            if t.contains(' ') {
                format!("\"{t}\"")
            } else {
                t
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The form fields of a SoundCloud upload, the file aside.
pub fn soundcloud_fields(job: &Job) -> Vec<(String, String)> {
    let sharing = match job.destination.privacy {
        Privacy::Public => "public",
        Privacy::Unlisted | Privacy::Private => "private",
    };
    let mut f = vec![
        ("track[title]".to_string(), job.meta.title.clone()),
        ("track[sharing]".to_string(), sharing.to_string()),
    ];
    if !job.meta.description.is_empty() {
        f.push(("track[description]".into(), job.meta.description.clone()));
    }
    if !job.meta.tags.is_empty() {
        f.push(("track[tag_list]".into(), soundcloud_tags(&job.meta.tags)));
    }
    f
}

/// A fresh SoundCloud token for `c`, from its refresh token.
pub fn soundcloud_refresh(token_url: &str, c: &SoundCloud) -> Result<SoundCloud, UploadError> {
    let r = agent()
        .post(token_url)
        .header("Accept", "application/json; charset=utf-8")
        .send_form([
            ("grant_type", "refresh_token"),
            ("client_id", c.client_id.as_str()),
            ("client_secret", c.client_secret.as_str()),
            ("refresh_token", c.refresh_token.as_str()),
            ("redirect_uri", c.redirect_uri.as_str()),
        ]);
    let a = answer(r.map_err(|e| UploadError::Retry {
        message: format!("SoundCloud sign-in: {e}"),
        after: None,
    })?);
    if !(200..300).contains(&a.status) {
        return Err(match failure("SoundCloud sign-in", &a) {
            UploadError::Fatal(m) => UploadError::Fatal(format!(
                "{m} — sign in again with `castwright-engine soundcloud-login`"
            )),
            other => other,
        });
    }
    tokens_into(c.clone(), &a.body)
        .ok_or_else(|| UploadError::Fatal("SoundCloud sign-in: no token in the answer".into()))
}

fn tokens_into(mut c: SoundCloud, body: &Value) -> Option<SoundCloud> {
    c.access_token = body["access_token"].as_str()?.to_string();
    if let Some(r) = body["refresh_token"].as_str() {
        c.refresh_token = r.to_string();
    }
    c.expires_ms = now_ms() + body["expires_in"].as_u64().unwrap_or(3600) * 1000;
    Some(c)
}

impl Sites {
    fn soundcloud_creds(&self) -> Result<SoundCloud, UploadError> {
        (self.soundcloud.load)()
            .map_err(UploadError::Fatal)?
            .ok_or_else(|| {
                UploadError::Fatal(
                    "not signed in to SoundCloud: run `castwright-engine soundcloud-login`".into(),
                )
            })
    }

    fn soundcloud_renew(&self, c: &SoundCloud) -> Result<SoundCloud, UploadError> {
        let fresh = soundcloud_refresh(&self.endpoints.soundcloud_token, c)?;
        // The old refresh token is spent: keep the new one before anything else.
        (self.soundcloud.save)(&fresh).map_err(|e| {
            UploadError::Fatal(format!("SoundCloud: the new sign-in couldn't be kept: {e}"))
        })?;
        Ok(fresh)
    }

    fn soundcloud(
        &self,
        job: &Job,
        file: &Path,
        ctl: &dyn Control,
    ) -> Result<Uploaded, UploadError> {
        let mut c = self.soundcloud_creds()?;
        if c.expires_ms <= now_ms() + REFRESH_EARLY_MS {
            c = self.soundcloud_renew(&c)?;
        }
        let url = format!(
            "{}/tracks",
            self.endpoints.soundcloud_api.trim_end_matches('/')
        );
        let form = Multipart::new(
            &soundcloud_fields(job),
            "track[asset_data]",
            file.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("recording.m4a"),
            content_type(file),
        );
        let agent = agent();
        let mut renewed = false;
        loop {
            let r = form.post(
                &agent,
                &url,
                &format!("OAuth {}", c.access_token),
                file,
                ctl,
            )?;
            let a = answer(r);
            match a.status {
                200..=299 => {
                    let id = a.body["urn"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| {
                            a.body["id"]
                                .as_u64()
                                .map(|n| format!("soundcloud:tracks:{n}"))
                        })
                        .unwrap_or_default();
                    return Ok(Uploaded {
                        id,
                        url: a.body["permalink_url"].as_str().map(str::to_owned),
                    });
                }
                401 if !renewed => {
                    renewed = true;
                    c = self.soundcloud_renew(&c)?;
                }
                401 => {
                    return Err(UploadError::Fatal(format!(
                        "{} — sign in again with `castwright-engine soundcloud-login`",
                        message("SoundCloud", &a)
                    )));
                }
                429 => {
                    // Track creation is limited; the answer says when it may go again.
                    let after = a.body["resume_at"]
                        .as_str()
                        .and_then(castwright_core::stream_events::parse_rfc3339)
                        .map(|t| {
                            Duration::from_millis(((t as u64) * 1000).saturating_sub(now_ms()))
                        })
                        .or(a.retry_after);
                    return Err(UploadError::Retry {
                        message: message("SoundCloud", &a),
                        after,
                    });
                }
                _ => return Err(failure("SoundCloud", &a)),
            }
        }
    }
}

// ---------- Mixcloud ----------

/// The form fields of a Mixcloud upload, the file aside.
pub fn mixcloud_fields(job: &Job) -> Vec<(String, String)> {
    let mut f = vec![("name".to_string(), job.meta.title.clone())];
    if !job.meta.description.is_empty() {
        f.push(("description".into(), job.meta.description.clone()));
    }
    for (i, t) in job.meta.tags.iter().take(5).enumerate() {
        f.push((format!("tags-{i}-tag"), t.clone()));
    }
    for (i, s) in job.sections.iter().enumerate() {
        match s {
            Section::Track {
                start_secs,
                artist,
                song,
            } => {
                f.push((
                    format!("sections-{i}-artist"),
                    artist.clone().unwrap_or_default(),
                ));
                f.push((format!("sections-{i}-song"), song.clone()));
                f.push((format!("sections-{i}-start_time"), start_secs.to_string()));
            }
            Section::Chapter { start_secs, title } => {
                f.push((format!("sections-{i}-chapter"), title.clone()));
                f.push((format!("sections-{i}-start_time"), start_secs.to_string()));
            }
        }
    }
    if job.destination.privacy != Privacy::Public {
        f.push(("unlisted".into(), "1".into()));
    }
    f
}

impl Sites {
    fn mixcloud(&self, job: &Job, file: &Path, ctl: &dyn Control) -> Result<Uploaded, UploadError> {
        let c = (self.mixcloud.load)()
            .map_err(UploadError::Fatal)?
            .ok_or_else(|| {
                UploadError::Fatal(
                    "not signed in to Mixcloud: run `castwright-engine mixcloud-login`".into(),
                )
            })?;
        let form = Multipart::new(
            &mixcloud_fields(job),
            "mp3",
            file.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("recording.m4a"),
            content_type(file),
        );
        let r = form.post(
            &agent(),
            &self.endpoints.mixcloud_upload,
            &format!("Bearer {}", c.access_token),
            file,
            ctl,
        )?;
        let a = answer(r);
        let rate_limited = a.body["error"]["type"].as_str() == Some("RateLimitException");
        if rate_limited {
            let after = a.body["error"]["retry_after"]
                .as_u64()
                .map(Duration::from_secs)
                .or(a.retry_after);
            return Err(UploadError::Retry {
                message: message("Mixcloud", &a),
                after,
            });
        }
        if a.status == 401 {
            return Err(UploadError::Fatal(format!(
                "{} — sign in again with `castwright-engine mixcloud-login`",
                message("Mixcloud", &a)
            )));
        }
        let ok = (200..300).contains(&a.status)
            && a.body["result"]["success"].as_bool() != Some(false)
            && a.body.get("error").is_none();
        if !ok {
            return Err(failure("Mixcloud", &a));
        }
        let key = a.body["result"]["key"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok(Uploaded {
            url: (!key.is_empty()).then(|| format!("https://www.mixcloud.com{key}")),
            id: key,
        })
    }
}

// ---------- signing in ----------

/// One site's OAuth authorization code flow with PKCE.
pub struct LoginSpec {
    pub site: &'static str,
    pub auth_url: &'static str,
    pub token_url: &'static str,
    pub port: u16,
}

/// What a sign-in got back.
pub struct Granted {
    pub redirect_uri: String,
    pub body: Value,
}

/// Runs the browser half of a sign-in: opens the consent page, waits for the redirect to
/// `http://127.0.0.1:<port>/callback`, and trades the code for tokens. Blocks.
pub fn login(spec: &LoginSpec, client_id: &str, client_secret: &str) -> Result<Granted, String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    use std::io::{BufRead, Write};

    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = b64.encode(youtube::random(32)?);
    let state = b64.encode(youtube::random(16)?);
    let challenge = b64.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let listener = std::net::TcpListener::bind(("127.0.0.1", spec.port))
        .map_err(|e| format!("127.0.0.1:{}: {e}", spec.port))?;
    let redirect = format!("http://127.0.0.1:{}/callback", spec.port);
    let url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        spec.auth_url,
        youtube::enc(client_id),
        youtube::enc(&redirect),
    );
    eprintln!(
        "Opening {}'s sign-in page. The app's redirect URI must be {redirect}. If no browser opens, visit this on this computer:\n\n{url}\n",
        spec.site
    );
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(&url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let (mut conn, query) = loop {
        let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = std::io::BufReader::new(conn.try_clone().map_err(|e| e.to_string())?)
            .read_line(&mut line);
        let query = line
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.split_once('?'))
            .map(|(_, q)| q.to_string())
            .unwrap_or_default();
        if query.contains("state=") {
            break (conn, query);
        }
        let _ = conn
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    let param = |name: &str| {
        query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == name).then(|| youtube::dec(v))
        })
    };
    let mut reply = |msg: &str| {
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Castwright</title><p style=\"font:16px system-ui;margin:3rem\">{msg}</p>"
        );
        let _ = write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    };
    if param("state").as_deref() != Some(state.as_str()) {
        reply("That sign-in didn't come from this request. Run it again.");
        return Err("the redirect's state didn't match".into());
    }
    let Some(code) = param("code") else {
        let why = param("error").unwrap_or_else(|| "no code".into());
        reply("The sign-in was cancelled.");
        return Err(format!("sign-in refused: {why}"));
    };
    let r = agent()
        .post(spec.token_url)
        .header("Accept", "application/json")
        .send_form([
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", verifier.as_str()),
            ("code", code.as_str()),
        ]);
    let a = answer(r.map_err(|e| format!("{} sign-in: {e}", spec.site))?);
    if !(200..300).contains(&a.status) || a.body["access_token"].as_str().is_none() {
        reply("The sign-in didn't work. Run it again.");
        return Err(message(&format!("{} sign-in", spec.site), &a));
    }
    reply(&format!(
        "Castwright is signed in to {}. You can close this tab.",
        spec.site
    ));
    Ok(Granted {
        redirect_uri: redirect,
        body: a.body,
    })
}

/// `castwright-engine soundcloud-login`: sign in and keep it in the keyring.
pub fn soundcloud_login(client_id: &str, client_secret: &str, port: u16) -> Result<(), String> {
    let g = login(
        &LoginSpec {
            site: "SoundCloud",
            auth_url: SOUNDCLOUD_AUTH,
            token_url: SOUNDCLOUD_TOKEN,
            port,
        },
        client_id,
        client_secret,
    )?;
    let c = tokens_into(
        SoundCloud {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            access_token: String::new(),
            refresh_token: String::new(),
            expires_ms: 0,
            redirect_uri: g.redirect_uri,
        },
        &g.body,
    )
    .ok_or("SoundCloud sign-in: no token in the answer")?;
    if c.refresh_token.is_empty() {
        return Err(
            "SoundCloud gave no refresh token: uploads would stop working within the hour".into(),
        );
    }
    (Keep::<SoundCloud>::keyring(SOUNDCLOUD_ACCOUNT).save)(&c)
}

/// `castwright-engine mixcloud-login`: sign in and keep it in the keyring.
pub fn mixcloud_login(client_id: &str, client_secret: &str, port: u16) -> Result<(), String> {
    let g = login(
        &LoginSpec {
            site: "Mixcloud",
            auth_url: MIXCLOUD_AUTH,
            token_url: MIXCLOUD_TOKEN,
            port,
        },
        client_id,
        client_secret,
    )?;
    let c = Mixcloud {
        client_id: client_id.into(),
        client_secret: client_secret.into(),
        access_token: g.body["access_token"]
            .as_str()
            .ok_or("Mixcloud sign-in: no token in the answer")?
            .into(),
    };
    (Keep::<Mixcloud>::keyring(MIXCLOUD_ACCOUNT).save)(&c)
}

// ---------- the engine's uploader ----------

/// Reads a recording file's length; GStreamer in the engine.
pub type Probe = Arc<dyn Fn(&Path) -> Result<u64, String> + Send + Sync>;
/// Joins recording files, or cuts a part of them, without re-encoding; GStreamer in the
/// engine. Returns where in the joined files the output starts.
pub type Join = Arc<
    dyn Fn(&[PathBuf], &Path, bool, Option<Cut>, &dyn Fn() -> bool) -> Result<u64, String>
        + Send
        + Sync,
>;

/// The engine's [`castwright_api::uploads::Uploader`].
pub struct EngineUploader {
    pub sites: Sites,
    /// The recording outputs' folders, as the running config has them.
    pub dirs: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    pub queue_file: PathBuf,
    pub probe: Probe,
    pub join: Join,
}

impl castwright_api::uploads::Uploader for EngineUploader {
    fn recording_dirs(&self) -> Vec<PathBuf> {
        (self.dirs)()
    }

    fn queue_file(&self) -> PathBuf {
        self.queue_file.clone()
    }

    /// `uploads/` in the first recording folder: beside the files, on the disk with room.
    fn media_dir(&self) -> PathBuf {
        self.recording_dirs()
            .first()
            .map(|d| d.join("uploads"))
            .unwrap_or_else(|| self.queue_file.with_file_name("upload-media"))
    }

    fn probe_ms(&self, path: &Path) -> Result<u64, String> {
        (self.probe)(path)
    }

    fn prepare(
        &self,
        files: &[PathBuf],
        out: &Path,
        audio_only: bool,
        cut: Option<Cut>,
        stop: &dyn Fn() -> bool,
    ) -> Result<u64, String> {
        (self.join)(files, out, audio_only, cut, stop)
    }

    fn upload(&self, job: &Job, file: &Path, ctl: &dyn Control) -> Result<Uploaded, UploadError> {
        self.sites.upload(job, file, ctl)
    }
}

#[cfg(test)]
mod tests;
