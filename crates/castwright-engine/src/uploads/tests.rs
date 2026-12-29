// SPDX-License-Identifier: AGPL-3.0-or-later
//! The three sites' uploads against in-process stand-ins: what each request carries, and how
//! YouTube's resumable upload carries on from the byte the server says it has.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use castwright_core::uploads::{
    Destination, Job, Meta, Privacy, Progress, Section, Site, State, StreamInfo, Trim,
};

use super::*;
use crate::youtube_chat::{DAILY_QUOTA, DAILY_UPLOADS, Ledger};

/// One request as the stand-in saw it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers
            .get(&k.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// What the stand-in answers: status, extra headers, body.
type Reply = (u16, Vec<(String, String)>, String);
type Handler = Box<dyn Fn(&Seen, usize) -> Reply + Send>;

/// A stand-in HTTP server: hands each request (and how many came before it) to `handler`.
fn server(handler: Handler) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let s = seen.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
            let mut req = Vec::new();
            let mut buf = [0u8; 65536];
            let end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break req.len(),
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&req[..end]).to_string();
            let mut lines = head.lines();
            let first = lines.next().unwrap_or_default().to_string();
            let headers: BTreeMap<String, String> = lines
                .filter_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
                })
                .collect();
            let length: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while req.len() < end + length {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let mut it = first.split(' ');
            let seen_req = Seen {
                method: it.next().unwrap_or_default().to_string(),
                path: it.next().unwrap_or_default().to_string(),
                headers,
                body: req[end.min(req.len())..].to_vec(),
            };
            let n = s.lock().unwrap().len();
            let (status, extra, body) = handler(&seen_req, n);
            s.lock().unwrap().push(seen_req);
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&body);
            let _ = c.write_all(out.as_bytes());
            let _ = c.flush();
            let _ = c.shutdown(std::net::Shutdown::Write);
        }
    });
    (base, seen)
}

#[derive(Default)]
struct Ctl {
    stop: AtomicBool,
    progress: Mutex<Vec<(u64, u64)>>,
    resume: Mutex<Vec<Option<String>>>,
    /// Stop once this many bytes have gone.
    stop_at: Option<u64>,
}

impl Control for Ctl {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn progress(&self, sent: u64, total: u64) {
        self.progress.lock().unwrap().push((sent, total));
        if self.stop_at.is_some_and(|at| sent >= at) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn resume_at(&self, uri: Option<&str>) {
        self.resume.lock().unwrap().push(uri.map(str::to_owned));
    }
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str, len: usize) -> (Self, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!(
            "cw-engine-uploads-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        (Self(path), bytes)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn job(site: Site, privacy: Privacy) -> Job {
    Job {
        id: 1,
        destination: Destination {
            id: "d".into(),
            site,
            enabled: true,
            privacy,
            title: "{title}".into(),
            description: "{chapters}".into(),
            tags: Vec::new(),
            audio_only: site.audio_only(),
            trim: Trim::Stream,
        },
        stream: 1,
        from_ms: 0,
        to_ms: 1,
        info: StreamInfo::default(),
        state: State::Uploading,
        created_ms: 0,
        updated_ms: 0,
        waiting: None,
        not_before_ms: None,
        attempts: 0,
        error: None,
        note: None,
        recording: None,
        meta: Meta {
            title: "Friday \"set\"".into(),
            description: "0:00 Start\n2:00 Intro".into(),
            tags: vec!["dj set".into(), "house".into()],
        },
        sections: vec![
            Section::Track {
                start_secs: 0,
                artist: Some("A".into()),
                song: "One".into(),
            },
            Section::Chapter {
                start_secs: 300,
                title: "Bench".into(),
            },
        ],
        file: None,
        progress: Progress::default(),
        resume: None,
        uploaded: None,
    }
}

fn sites(base: &str, ledger: Option<Arc<Ledger>>) -> Sites {
    let b = base.to_string();
    let none_sc: Keep<SoundCloud> = Keep {
        load: Arc::new(|| Ok(None)),
        save: Arc::new(|_| Ok(())),
    };
    let none_mc: Keep<Mixcloud> = Keep {
        load: Arc::new(|| Ok(None)),
        save: Arc::new(|_| Ok(())),
    };
    Sites {
        endpoints: Endpoints {
            youtube_upload: format!("{base}/upload/youtube/v3"),
            soundcloud_api: format!("{base}/sc"),
            soundcloud_token: format!("{base}/sc-token"),
            mixcloud_upload: format!("{base}/mc/"),
        },
        youtube: Arc::new(move || Ok(youtube::Api::at(&b, "yt-token", ledger.clone()))),
        soundcloud: none_sc,
        mixcloud: none_mc,
        chunk: 256 * 1024,
    }
}

/// Parses `Content-Range: bytes a-b/total`.
fn range_of(s: &Seen) -> Option<(u64, u64)> {
    let r = s.header("content-range")?.strip_prefix("bytes ")?;
    let (span, _) = r.split_once('/')?;
    let (a, b) = span.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

#[test]
fn a_youtube_upload_carries_on_from_the_byte_youtube_says_it_has() {
    let (file, bytes) = TempFile::new("yt.mkv", 700_000);
    let total = bytes.len() as u64;
    // The server keeps what it took; the second chunk "fails" after keeping only part of it.
    let kept = Arc::new(Mutex::new(Vec::<u8>::new()));
    let k = kept.clone();
    let (base, seen) = server(Box::new(move |r, _| {
        let session = vec![("Location".to_string(), "SESSION".to_string())];
        if r.method == "POST" {
            return (200, session, String::new());
        }
        let mut kept = k.lock().unwrap();
        match range_of(r) {
            Some((a, _)) if a as usize == kept.len() => {
                if a == 262_144 && kept.len() == 262_144 && r.body.len() == 262_144 {
                    // Took 100 000 bytes of this chunk, then fell over.
                    kept.extend_from_slice(&r.body[..100_000]);
                    return (503, vec![], r#"{"error":{"message":"backend"}}"#.into());
                }
                kept.extend_from_slice(&r.body);
                if kept.len() as u64 == total {
                    (200, vec![], r#"{"id":"VIDEO1"}"#.into())
                } else {
                    (
                        308,
                        vec![("Range".into(), format!("bytes=0-{}", kept.len() - 1))],
                        String::new(),
                    )
                }
            }
            // A status query, `bytes */total`: what it has, if anything.
            _ if kept.is_empty() => (308, vec![], String::new()),
            _ => (
                308,
                vec![("Range".into(), format!("bytes=0-{}", kept.len() - 1))],
                String::new(),
            ),
        }
    }));
    let ledger = Ledger::open(None, DAILY_QUOTA);
    let s = sites(&base, Some(ledger.clone()));
    let ctl = Ctl::default();
    let mut j = job(Site::Youtube, Privacy::Unlisted);
    // Start with a session from "an earlier run" so the stand-in's relative Location isn't
    // needed: the first thing asked is where it stands (nothing yet).
    j.resume = Some(format!("{base}/session/1"));
    let up = s.upload(&j, &file.0, &ctl).unwrap();
    assert_eq!(up.id, "VIDEO1");
    assert_eq!(up.url.as_deref(), Some("https://youtu.be/VIDEO1"));
    assert_eq!(
        *kept.lock().unwrap(),
        bytes,
        "YouTube got the file, whole and in order"
    );
    let seen = seen.lock().unwrap().clone();
    // First a status query, then chunks; after the 503 a status query, and the next chunk
    // starts at the byte YouTube said, not where the failed one ended.
    assert_eq!(seen[0].header("content-range"), Some("bytes */700000"));
    let puts: Vec<(u64, u64)> = seen.iter().filter_map(range_of).collect();
    assert_eq!(puts[0], (0, 262_143));
    assert_eq!(puts[1], (262_144, 524_287));
    assert!(puts.contains(&(362_144, 362_144 + 262_143)), "{puts:?}");
    assert!(
        seen.iter()
            .all(|r| r.header("authorization") == Some("Bearer yt-token"))
    );
    // A resumed session costs no quota: only starting one does.
    assert_eq!(ledger.used(), 0);
    assert_eq!(ctl.progress.lock().unwrap().last(), Some(&(total, total)));
}

#[test]
fn a_new_youtube_upload_starts_a_session_with_the_videos_metadata_and_pays_for_it() {
    let (file, bytes) = TempFile::new("yt-new.mkv", 300_000);
    let (base, seen) = {
        let base_cell: Arc<Mutex<String>> = Arc::default();
        let bc = base_cell.clone();
        let (base, seen) = server(Box::new(move |r, _| {
            if r.method == "POST" {
                let loc = format!("{}/session/new", bc.lock().unwrap());
                return (200, vec![("Location".into(), loc)], String::new());
            }
            match range_of(r) {
                Some((_, b)) if b + 1 == 300_000 => (201, vec![], r#"{"id":"V2"}"#.into()),
                Some((_, b)) => (
                    308,
                    vec![("Range".into(), format!("bytes=0-{b}"))],
                    String::new(),
                ),
                None => (308, vec![], String::new()),
            }
        }));
        *base_cell.lock().unwrap() = base.clone();
        (base, seen)
    };
    let ledger = Ledger::open(None, DAILY_QUOTA);
    let s = sites(&base, Some(ledger.clone()));
    let ctl = Ctl::default();
    let up = s
        .upload(&job(Site::Youtube, Privacy::Private), &file.0, &ctl)
        .unwrap();
    assert_eq!(up.id, "V2");
    let seen = seen.lock().unwrap().clone();
    let post = &seen[0];
    assert_eq!(post.method, "POST");
    assert_eq!(
        post.path,
        "/upload/youtube/v3/videos?uploadType=resumable&part=snippet,status"
    );
    assert_eq!(post.header("x-upload-content-length"), Some("300000"));
    assert_eq!(
        post.header("x-upload-content-type"),
        Some("video/x-matroska")
    );
    let meta: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(meta["snippet"]["title"], "Friday \"set\"");
    assert_eq!(meta["snippet"]["tags"], json!(["dj set", "house"]));
    assert_eq!(meta["status"]["privacyStatus"], "private");
    assert_eq!(meta["status"]["selfDeclaredMadeForKids"], false);
    // The session was kept at once, for a restart; the chunks went to it.
    assert_eq!(
        *ctl.resume.lock().unwrap(),
        [Some(format!("{base}/session/new"))]
    );
    assert!(seen[1..].iter().all(|r| r.path == "/session/new"));
    let body: Vec<u8> = seen[1..].iter().flat_map(|r| r.body.clone()).collect();
    assert_eq!(body, bytes);
    assert_eq!(ledger.used(), 0, "an upload takes no quota units");
    for _ in 1..DAILY_UPLOADS {
        assert!(ledger.upload_allowed());
        ledger.charge_upload();
    }
    assert!(
        !ledger.upload_allowed(),
        "the upload was the first of the day's 100"
    );
}

#[test]
fn a_gone_youtube_session_starts_over_and_a_spent_day_of_uploads_waits() {
    let (file, _) = TempFile::new("yt-gone.mkv", 1000);
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let bc = base_cell.clone();
    let (base, seen) = server(Box::new(move |r, _| {
        if r.method == "POST" {
            let loc = format!("{}/session/fresh", bc.lock().unwrap());
            return (200, vec![("Location".into(), loc)], String::new());
        }
        if r.path == "/session/old" {
            return (404, vec![], String::new());
        }
        (200, vec![], r#"{"id":"V3"}"#.into())
    }));
    *base_cell.lock().unwrap() = base.clone();
    let s = sites(&base, Some(Ledger::open(None, DAILY_QUOTA)));
    let ctl = Ctl::default();
    let mut j = job(Site::Youtube, Privacy::Public);
    j.resume = Some(format!("{base}/session/old"));
    assert_eq!(s.upload(&j, &file.0, &ctl).unwrap().id, "V3");
    assert_eq!(
        *ctl.resume.lock().unwrap(),
        [None, Some(format!("{base}/session/fresh"))]
    );
    // Today's uploads all used: nothing is asked of YouTube.
    let ledger = Ledger::open(None, DAILY_QUOTA);
    for _ in 0..DAILY_UPLOADS {
        ledger.charge_upload();
    }
    let before = seen.lock().unwrap().len();
    let s = sites(&base, Some(ledger));
    let e = s
        .upload(
            &job(Site::Youtube, Privacy::Public),
            &file.0,
            &Ctl::default(),
        )
        .unwrap_err();
    assert!(matches!(e, UploadError::Quota(_)), "{e:?}");
    assert_eq!(seen.lock().unwrap().len(), before);
}

/// The form fields of a multipart body, the file's as `(name, bytes)`.
/// A form's file part: field name, file name, bytes.
type FilePart = (String, String, Vec<u8>);

fn form(r: &Seen) -> (BTreeMap<String, String>, Option<FilePart>) {
    let ct = r.header("content-type").unwrap();
    let boundary = ct.split("boundary=").nth(1).unwrap();
    let sep = format!("--{boundary}");
    let body = &r.body;
    let mut fields = BTreeMap::new();
    let mut file = None;
    let mut parts = Vec::new();
    let mut at = 0;
    while let Some(i) = body[at..]
        .windows(sep.len())
        .position(|w| w == sep.as_bytes())
    {
        parts.push(at + i);
        at += i + sep.len();
    }
    for w in parts.windows(2) {
        let part = &body[w[0] + sep.len() + 2..w[1] - 2];
        let split = part.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&part[..split]).to_string();
        let value = part[split + 4..].to_vec();
        let name = head
            .split("name=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        if let Some(fname) = head.split("filename=\"").nth(1) {
            file = Some((name, fname.split('"').next().unwrap().to_string(), value));
        } else {
            fields.insert(name, String::from_utf8(value).unwrap());
        }
    }
    (fields, file)
}

#[test]
fn soundcloud_gets_the_tracks_fields_and_a_lapsed_token_is_refreshed_first() {
    let (file, bytes) = TempFile::new("1-audio.m4a", 50_000);
    let (base, seen) = server(Box::new(|r, _| {
        if r.path == "/sc-token" {
            return (
                200,
                vec![],
                r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3599}"#
                    .into(),
            );
        }
        (
            201,
            vec![],
            r#"{"urn":"soundcloud:tracks:42","permalink_url":"https://soundcloud.com/x/friday"}"#
                .into(),
        )
    }));
    let stored = Arc::new(Mutex::new(Some(SoundCloud {
        client_id: "cid".into(),
        client_secret: "csecret".into(),
        access_token: "old-access".into(),
        refresh_token: "old-refresh".into(),
        expires_ms: 0,
        redirect_uri: "http://127.0.0.1:8977/callback".into(),
    })));
    let (l, sv) = (stored.clone(), stored.clone());
    let s = Sites {
        soundcloud: Keep {
            load: Arc::new(move || Ok(l.lock().unwrap().clone())),
            save: Arc::new(move |c| {
                *sv.lock().unwrap() = Some(c.clone());
                Ok(())
            }),
        },
        ..sites(&base, None)
    };
    let ctl = Ctl::default();
    let up = s
        .upload(&job(Site::Soundcloud, Privacy::Private), &file.0, &ctl)
        .unwrap();
    assert_eq!(up.id, "soundcloud:tracks:42");
    assert_eq!(up.url.as_deref(), Some("https://soundcloud.com/x/friday"));
    let seen = seen.lock().unwrap().clone();
    // The refresh: single-use, so the new pair was kept.
    let refresh = String::from_utf8(seen[0].body.clone()).unwrap();
    for kv in [
        "grant_type=refresh_token",
        "client_id=cid",
        "client_secret=csecret",
        "refresh_token=old-refresh",
    ] {
        assert!(refresh.contains(kv), "{refresh}");
    }
    let kept = stored.lock().unwrap().clone().unwrap();
    assert_eq!(kept.access_token, "new-access");
    assert_eq!(kept.refresh_token, "new-refresh");
    assert!(kept.expires_ms > now_ms());
    // The upload.
    let post = &seen[1];
    assert_eq!(post.path, "/sc/tracks");
    assert_eq!(post.header("authorization"), Some("OAuth new-access"));
    let (fields, file_part) = form(post);
    assert_eq!(fields["track[title]"], "Friday \"set\"");
    assert_eq!(fields["track[sharing]"], "private");
    assert_eq!(fields["track[description]"], "0:00 Start\n2:00 Intro");
    assert_eq!(fields["track[tag_list]"], "\"dj set\" house");
    let (name, fname, data) = file_part.unwrap();
    assert_eq!(name, "track[asset_data]");
    assert_eq!(fname, "1-audio.m4a");
    assert_eq!(data, bytes);
    assert_eq!(ctl.progress.lock().unwrap().last(), Some(&(50_000, 50_000)));
}

#[test]
fn a_refused_soundcloud_token_is_refreshed_once_and_the_upload_sent_again() {
    let (file, _) = TempFile::new("2-audio.m4a", 1000);
    let (base, seen) = server(Box::new(|r, n| {
        if r.path == "/sc-token" {
            return (
                200,
                vec![],
                r#"{"access_token":"fresh","refresh_token":"r2"}"#.into(),
            );
        }
        if n == 0 {
            return (401, vec![], r#"{"error":"invalid_token"}"#.into());
        }
        (201, vec![], r#"{"id":7}"#.into())
    }));
    let s = Sites {
        soundcloud: Keep {
            load: Arc::new(|| {
                Ok(Some(SoundCloud {
                    client_id: "c".into(),
                    client_secret: "s".into(),
                    access_token: "stale".into(),
                    refresh_token: "r1".into(),
                    expires_ms: u64::MAX,
                    redirect_uri: String::new(),
                }))
            }),
            save: Arc::new(|_| Ok(())),
        },
        ..sites(&base, None)
    };
    let up = s
        .upload(
            &job(Site::Soundcloud, Privacy::Public),
            &file.0,
            &Ctl::default(),
        )
        .unwrap();
    assert_eq!(up.id, "soundcloud:tracks:7");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0].header("authorization"), Some("OAuth stale"));
    assert_eq!(seen[1].path, "/sc-token");
    assert_eq!(seen[2].header("authorization"), Some("OAuth fresh"));
    assert_eq!(form(&seen[2]).0["track[sharing]"], "public");
}

#[test]
fn mixcloud_gets_its_fields_sections_and_the_audio_in_mp3() {
    let (file, bytes) = TempFile::new("3-audio.m4a", 20_000);
    let (base, seen) = server(Box::new(|_, _| {
        (
            200,
            vec![],
            r#"{"result":{"success":true,"key":"/someone/friday-set/"}}"#.into(),
        )
    }));
    let s = Sites {
        mixcloud: Keep {
            load: Arc::new(|| {
                Ok(Some(Mixcloud {
                    client_id: "c".into(),
                    client_secret: "s".into(),
                    access_token: "mc-token".into(),
                }))
            }),
            save: Arc::new(|_| Ok(())),
        },
        ..sites(&base, None)
    };
    let mut j = job(Site::Mixcloud, Privacy::Unlisted);
    j.meta.tags = (0..7).map(|i| format!("t{i}")).collect();
    let up = s.upload(&j, &file.0, &Ctl::default()).unwrap();
    assert_eq!(up.id, "/someone/friday-set/");
    assert_eq!(
        up.url.as_deref(),
        Some("https://www.mixcloud.com/someone/friday-set/")
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0].path, "/mc/");
    assert_eq!(seen[0].header("authorization"), Some("Bearer mc-token"));
    let (f, file_part) = form(&seen[0]);
    assert_eq!(f["name"], "Friday \"set\"");
    assert_eq!(f["description"], "0:00 Start\n2:00 Intro");
    assert_eq!(f["tags-0-tag"], "t0");
    assert_eq!(f["tags-4-tag"], "t4");
    assert!(!f.contains_key("tags-5-tag"));
    assert_eq!(f["sections-0-artist"], "A");
    assert_eq!(f["sections-0-song"], "One");
    assert_eq!(f["sections-0-start_time"], "0");
    assert_eq!(f["sections-1-chapter"], "Bench");
    assert_eq!(f["sections-1-start_time"], "300");
    assert_eq!(f["unlisted"], "1");
    let (name, _, data) = file_part.unwrap();
    assert_eq!(name, "mp3");
    assert_eq!(data, bytes);
}

#[test]
fn mixclouds_rate_limit_waits_as_long_as_it_says_and_no_sign_in_fails_clearly() {
    let (file, _) = TempFile::new("4-audio.m4a", 100);
    let (base, _) = server(Box::new(|_, _| {
        (
            403,
            vec![],
            r#"{"error":{"type":"RateLimitException","message":"slow down","retry_after":452}}"#
                .into(),
        )
    }));
    let s = Sites {
        mixcloud: Keep {
            load: Arc::new(|| {
                Ok(Some(Mixcloud {
                    client_id: "c".into(),
                    client_secret: "s".into(),
                    access_token: "t".into(),
                }))
            }),
            save: Arc::new(|_| Ok(())),
        },
        ..sites(&base, None)
    };
    let e = s
        .upload(
            &job(Site::Mixcloud, Privacy::Public),
            &file.0,
            &Ctl::default(),
        )
        .unwrap_err();
    assert_eq!(
        e,
        UploadError::Retry {
            message: "Mixcloud: slow down (HTTP 403)".into(),
            after: Some(Duration::from_secs(452)),
        }
    );
    let e = sites(&base, None)
        .upload(
            &job(Site::Mixcloud, Privacy::Public),
            &file.0,
            &Ctl::default(),
        )
        .unwrap_err();
    assert!(
        matches!(&e, UploadError::Fatal(m) if m.contains("mixcloud-login")),
        "{e:?}"
    );
}

#[test]
fn an_upload_stops_mid_body_when_told() {
    let (file, _) = TempFile::new("5-audio.m4a", 2_000_000);
    let (base, _) = server(Box::new(|_, _| (201, vec![], r#"{"id":1}"#.into())));
    let s = Sites {
        soundcloud: Keep {
            load: Arc::new(|| {
                Ok(Some(SoundCloud {
                    client_id: "c".into(),
                    client_secret: "s".into(),
                    access_token: "t".into(),
                    refresh_token: "r".into(),
                    expires_ms: u64::MAX,
                    redirect_uri: String::new(),
                }))
            }),
            save: Arc::new(|_| Ok(())),
        },
        ..sites(&base, None)
    };
    let ctl = Ctl {
        stop_at: Some(500_000),
        ..Default::default()
    };
    let e = s
        .upload(&job(Site::Soundcloud, Privacy::Public), &file.0, &ctl)
        .unwrap_err();
    assert_eq!(e, UploadError::Stopped);
    let last = ctl.progress.lock().unwrap().last().copied().unwrap();
    assert!(last.0 < 2_000_000, "{last:?}");
}

#[test]
fn sign_ins_never_show_their_secrets() {
    let sc = SoundCloud {
        client_id: "cid".into(),
        client_secret: "SECRET".into(),
        access_token: "ACCESS".into(),
        refresh_token: "REFRESH".into(),
        expires_ms: 1,
        redirect_uri: String::new(),
    };
    let mc = Mixcloud {
        client_id: "cid".into(),
        client_secret: "SECRET".into(),
        access_token: "ACCESS".into(),
    };
    for s in [format!("{sc:?}"), format!("{mc:?}")] {
        assert!(
            !s.contains("SECRET") && !s.contains("ACCESS") && !s.contains("REFRESH"),
            "{s}"
        );
    }
    assert_eq!(
        soundcloud_tags(&["a b".into(), "c\"d".into()]),
        "\"a b\" cd"
    );
    assert_eq!(next_byte(Some("bytes=0-99")), 100);
    assert_eq!(next_byte(None), 0);
}
