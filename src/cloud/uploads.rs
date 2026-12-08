//! Upload queue: one worker thread uploads clips to every enabled provider, one at a time.
//! Jobs are kept in SQLite (`%APPDATA%\ClipZero\uploads.db`), so queued uploads survive a
//! restart (an interrupted upload starts over). Failed jobs stay listed with their error
//! until retried or cleared.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use rusqlite::{Connection, params};

use super::{Error, gdrive, metered, s3::S3, secret, unix_now};
use crate::settings::{Provider, ProviderKind, Settings};

pub enum Command {
    /// Uploads a clip to every enabled provider.
    Enqueue(PathBuf),
    Retry(i64),
    Cancel(i64),
    /// Removes finished, failed and canceled jobs from the list.
    Clear,
    CopyLink(i64),
    /// Measures space used per provider.
    Refresh,
    Settings(Box<Settings>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Queued,
    Uploading,
    Done,
    Failed,
    Canceled,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Uploading => "uploading",
            State::Done => "done",
            State::Failed => "failed",
            State::Canceled => "canceled",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "uploading" => State::Uploading,
            "done" => State::Done,
            "failed" => State::Failed,
            "canceled" => State::Canceled,
            _ => State::Queued,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub path: PathBuf,
    pub provider: String,
    pub state: State,
    /// S3 object key or Google Drive file id.
    pub remote: String,
    pub url: String,
    pub error: String,
    pub size: u64,
    pub sent: u64,
}

pub enum Update {
    Jobs(Vec<Job>),
    Progress { id: i64, sent: u64 },
    /// Waiting because the connection is metered.
    Waiting(bool),
    Uploaded { path: PathBuf, provider: String },
    Failed { path: PathBuf, provider: String, error: String },
    /// The local file went to the Recycle Bin after a complete upload.
    Recycled(PathBuf),
    Link(Result<String, String>),
    /// Space used per provider id (or an error).
    Usage(Vec<(String, Result<u64, String>)>),
}

pub struct Uploads {
    tx: Sender<Command>,
}

impl Uploads {
    pub fn spawn(db: PathBuf, settings: Settings, on_update: impl Fn(Update) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("uploads".into())
            .spawn(move || {
                let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
                match Worker::open(&db, settings, &on_update) {
                    Ok(mut w) => w.run(rx),
                    Err(e) => crate::log::log(format!("upload queue unavailable: {e}")),
                }
            })
            .expect("upload thread");
        Self { tx }
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }
}

/// Provider name as shown in the UI.
pub fn provider_name(p: &Provider) -> String {
    match p.kind {
        ProviderKind::S3 => format!("{} · {}", super::s3::service_name(&p.endpoint), p.bucket),
        ProviderKind::Drive if p.account.is_empty() => "Google Drive".into(),
        ProviderKind::Drive => format!("Google Drive · {}", p.account),
    }
}

/// "ClipZero" → "ClipZero/", "" → "".
pub fn prefix(folder: &str) -> String {
    let f = folder.trim().trim_matches('/');
    if f.is_empty() { String::new() } else { format!("{f}/") }
}

#[allow(clippy::large_enum_variant)] // one per upload job
enum Client {
    S3(S3, String),
    Drive(gdrive::Drive, Provider),
}

fn client(p: &Provider) -> Result<Client, Error> {
    let secret = secret::get(&p.id).ok_or("the provider's secret is missing; edit the provider and enter it again")?;
    Ok(match p.kind {
        ProviderKind::S3 => Client::S3(
            S3 { endpoint: p.endpoint.clone(), region: p.region.clone(), bucket: p.bucket.clone(), access_key: p.access_key_id.clone(), secret, public_url: p.public_url.clone() },
            prefix(&p.folder),
        ),
        ProviderKind::Drive => {
            let (id, client_secret) = drive_client(p).ok_or("no Google OAuth client is configured")?;
            Client::Drive(gdrive::Drive::new(&id, &client_secret, &secret, gdrive::Endpoints::default()), p.clone())
        }
    })
}

/// The OAuth client for a Drive provider: its own, or the built-in one.
pub fn drive_client(p: &Provider) -> Option<(String, String)> {
    if !p.client_id.is_empty() {
        return Some((p.client_id.clone(), secret::get(&format!("{}/client", p.id)).unwrap_or_default()));
    }
    gdrive::BUILT_IN_CLIENT.map(|(a, b)| (a.to_string(), b.to_string()))
}

struct Worker<'a> {
    db: Connection,
    settings: Settings,
    on_update: &'a dyn Fn(Update),
    folders: HashMap<String, String>,
    waiting: bool,
}

impl<'a> Worker<'a> {
    fn open(path: &Path, settings: Settings, on_update: &'a dyn Fn(Update)) -> Result<Self, Error> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                id INTEGER PRIMARY KEY, path TEXT NOT NULL, provider TEXT NOT NULL, state TEXT NOT NULL,
                remote TEXT NOT NULL DEFAULT '', url TEXT NOT NULL DEFAULT '', error TEXT NOT NULL DEFAULT '',
                size INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
             UPDATE jobs SET state = 'queued' WHERE state = 'uploading';",
        )?;
        Ok(Self { db, settings, on_update, folders: HashMap::new(), waiting: false })
    }

    /// The newest jobs, for the window.
    fn jobs(&self) -> Vec<Job> {
        self.query("ORDER BY id DESC LIMIT 200")
    }

    fn query(&self, tail: &str) -> Vec<Job> {
        let Ok(mut q) = self.db.prepare(&format!("SELECT id, path, provider, state, remote, url, error, size FROM jobs {tail}")) else { return vec![] };
        q.query_map([], |r| {
            Ok(Job {
                id: r.get(0)?,
                path: PathBuf::from(r.get::<_, String>(1)?),
                provider: r.get(2)?,
                state: State::parse(&r.get::<_, String>(3)?),
                remote: r.get(4)?,
                url: r.get(5)?,
                error: r.get(6)?,
                size: r.get::<_, i64>(7)? as u64,
                sent: 0,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    fn publish(&self) {
        (self.on_update)(Update::Jobs(self.jobs()));
    }

    fn set_state(&self, id: i64, state: State, error: &str) {
        let _ = self.db.execute("UPDATE jobs SET state = ?2, error = ?3 WHERE id = ?1", params![id, state.as_str(), error]);
    }

    fn provider(&self, id: &str) -> Option<&Provider> {
        self.settings.providers.iter().find(|p| p.id == id)
    }

    fn run(&mut self, rx: Receiver<Command>) {
        self.publish();
        let mut pending: Vec<Command> = Vec::new();
        loop {
            // Commands first; wait for one when there is nothing to upload.
            let next = self.next_job();
            let timeout = if next.is_some() && !self.waiting { Duration::ZERO } else { Duration::from_secs(30) };
            if pending.is_empty() {
                match rx.recv_timeout(timeout) {
                    Ok(c) => pending.push(c),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                pending.extend(rx.try_iter());
            }
            for c in std::mem::take(&mut pending) {
                self.command(c);
            }
            let Some(job) = self.next_job() else { continue };
            let waiting = !self.settings.upload_on_metered && metered();
            if waiting != self.waiting {
                self.waiting = waiting;
                (self.on_update)(Update::Waiting(waiting));
            }
            if !waiting {
                self.upload(job, &rx, &mut pending);
            }
        }
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::Enqueue(path) => {
                let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                for p in self.settings.providers.iter().filter(|p| p.enabled) {
                    let busy: bool = self
                        .db
                        .query_row("SELECT COUNT(*) FROM jobs WHERE path = ?1 AND provider = ?2 AND state IN ('queued', 'uploading')", params![path.to_string_lossy(), p.id], |r| r.get::<_, i64>(0))
                        .is_ok_and(|n| n > 0);
                    if !busy {
                        let _ = self.db.execute(
                            "INSERT INTO jobs (path, provider, state, size, created) VALUES (?1, ?2, 'queued', ?3, ?4)",
                            params![path.to_string_lossy(), p.id, size as i64, unix_now()],
                        );
                    }
                }
                self.publish();
            }
            Command::Retry(id) => {
                let _ = self.db.execute("UPDATE jobs SET state = 'queued', error = '' WHERE id = ?1 AND state IN ('failed', 'canceled')", params![id]);
                self.publish();
            }
            Command::Cancel(id) => {
                let _ = self.db.execute("UPDATE jobs SET state = 'canceled' WHERE id = ?1 AND state = 'queued'", params![id]);
                self.publish();
            }
            Command::Clear => {
                let _ = self.db.execute("DELETE FROM jobs WHERE state IN ('done', 'failed', 'canceled')", []);
                self.publish();
            }
            Command::CopyLink(id) => {
                let job = self.jobs().into_iter().find(|j| j.id == id);
                let link = (|| -> Result<String, Error> {
                    let job = job.ok_or("the upload is gone")?;
                    if !job.url.is_empty() {
                        return Ok(job.url);
                    }
                    match client(self.provider(&job.provider).ok_or("the provider was removed")?)? {
                        Client::S3(s3, _) => s3.link(&job.remote),
                        Client::Drive(..) => Err("no link for this upload".into()),
                    }
                })();
                (self.on_update)(Update::Link(link.map_err(|e| e.to_string())));
            }
            Command::Refresh => {
                let usage = self
                    .settings
                    .providers
                    .iter()
                    .map(|p| {
                        let used = client(p).and_then(|c| match c {
                            Client::S3(s3, prefix) => s3.usage(&prefix),
                            Client::Drive(d, _) => d.account().map(|a| a.usage),
                        });
                        (p.id.clone(), used.map_err(|e| e.to_string()))
                    })
                    .collect();
                (self.on_update)(Update::Usage(usage));
            }
            Command::Settings(s) => {
                self.settings = *s;
                self.folders.clear();
                self.publish();
            }
        }
    }

    /// The oldest queued job whose provider is still enabled.
    fn next_job(&self) -> Option<Job> {
        // Straight from the table: the window's list holds only the newest 200 jobs.
        self.query("WHERE state = 'queued' ORDER BY id").into_iter().find(|j| j.state == State::Queued && self.provider(&j.provider).is_some_and(|p| p.enabled))
    }

    fn upload(&mut self, mut job: Job, rx: &Receiver<Command>, pending: &mut Vec<Command>) {
        let Some(p) = self.provider(&job.provider).cloned() else { return };
        self.set_state(job.id, State::Uploading, "");
        job.state = State::Uploading;
        self.publish();
        let started = Instant::now();
        let mut last = Instant::now();
        let id = job.id;
        let on_update = self.on_update;
        // Progress also watches for a cancel of this job; other commands wait until the upload ends.
        let mut progress = |sent: u64| {
            for c in rx.try_iter() {
                match c {
                    Command::Cancel(i) if i == id => return false,
                    c => pending.push(c),
                }
            }
            if last.elapsed() > Duration::from_millis(250) {
                last = Instant::now();
                on_update(Update::Progress { id, sent });
            }
            true
        };
        let name = job.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let game = self.game_folder(&job.path);
        let result = (|| -> Result<(String, String), Error> {
            if !job.path.exists() {
                return Err("the clip file no longer exists".into());
            }
            match client(&p)? {
                Client::S3(s3, prefix) => {
                    let key = format!("{prefix}{game}{name}");
                    s3.upload(&job.path, &key, &mut progress)?;
                    let url = if s3.public_url.trim().is_empty() { String::new() } else { s3.link(&key)? };
                    Ok((key, url))
                }
                Client::Drive(d, p) => {
                    let folder = match self.folders.get(&p.id) {
                        Some(f) => f.clone(),
                        None => {
                            let f = d.folder(if p.folder.trim().is_empty() { "ClipZero" } else { p.folder.trim() })?;
                            self.folders.insert(p.id.clone(), f.clone());
                            f
                        }
                    };
                    let (file, link) = d.upload(&job.path, &folder, &name, &mut progress)?;
                    if p.share_links {
                        d.share(&file)?;
                    }
                    Ok((file, link))
                }
            }
        })();
        match result {
            Ok((remote, url)) => {
                let _ = self.db.execute("UPDATE jobs SET state = 'done', remote = ?2, url = ?3, error = '' WHERE id = ?1", params![id, remote, url]);
                crate::log::log(format!("uploaded {} to {} in {:.1} s", job.path.display(), provider_name(&p), started.elapsed().as_secs_f64()));
                (self.on_update)(Update::Uploaded { path: job.path.clone(), provider: provider_name(&p) });
                self.recycle_if_complete(&job.path);
            }
            Err(e) if e.is::<super::http::Canceled>() => self.set_state(id, State::Canceled, ""),
            Err(e) => {
                crate::log::log(format!("upload of {} to {} failed: {e}", job.path.display(), provider_name(&p)));
                self.set_state(id, State::Failed, &e.to_string());
                (self.on_update)(Update::Failed { path: job.path.clone(), provider: provider_name(&p), error: e.to_string() });
            }
        }
        self.publish();
    }

    /// "<Game>/" when the clip is in a game subfolder of the clips folder.
    fn game_folder(&self, path: &Path) -> String {
        match path.parent() {
            Some(dir) if dir != self.settings.clips_dir => dir.file_name().map_or(String::new(), |n| format!("{}/", n.to_string_lossy())),
            _ => String::new(),
        }
    }

    /// With "delete after upload": recycles the clip once every enabled provider has it.
    fn recycle_if_complete(&self, path: &Path) {
        if !self.settings.delete_after_upload {
            return;
        }
        let done = |p: &Provider| {
            self.db
                .query_row("SELECT COUNT(*) FROM jobs WHERE path = ?1 AND provider = ?2 AND state = 'done'", params![path.to_string_lossy(), p.id], |r| r.get::<_, i64>(0))
                .is_ok_and(|n| n > 0)
        };
        let complete = self.settings.providers.iter().filter(|p| p.enabled).all(done);
        if complete && crate::library::recycle(path).is_ok() {
            crate::log::log(format!("moved {} to the Recycle Bin after upload", path.display()));
            (self.on_update)(Update::Recycled(path.to_path_buf()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_prefixes() {
        assert_eq!(prefix(" /ClipZero/ "), "ClipZero/");
        assert_eq!(prefix(""), "");
        let p = Provider { kind: ProviderKind::S3, endpoint: "https://x.r2.cloudflarestorage.com".into(), bucket: "clips".into(), ..Default::default() };
        assert_eq!(provider_name(&p), "Cloudflare R2 · clips");
    }

    #[test]
    fn queued_jobs_behind_200_finished_ones_still_run() {
        let db = std::env::temp_dir().join(format!("clipzero_uploads_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let p = Provider { id: "p".into(), enabled: true, ..Default::default() };
        let w = Worker::open(&db, Settings { providers: vec![p], ..Default::default() }, &|_| {}).unwrap();
        for i in 1..=300 {
            let state = if i <= 100 { "queued" } else { "done" };
            w.db.execute("INSERT INTO jobs (path, provider, state, created) VALUES (?1, 'p', ?2, 0)", params![format!("c{i}.mp4"), state]).unwrap();
        }
        assert_eq!(w.next_job().map(|j| j.id), Some(1));
        drop(w);
        std::fs::remove_file(db).unwrap();
    }
}
