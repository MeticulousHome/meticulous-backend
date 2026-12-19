//! Looking online for a newer template list.
//!
//! A background task, never a request, does the fetching ([`Schedule`]):
//!
//! - a first look a random while after the server listens. A request does not
//!   bring it forward: the Dial asks for the list as it starts, and machines
//!   that start together (a power cut, a nightly restart) must not all ask in
//!   the same seconds;
//! - after a look that got a valid answer (a newer list, or none newer),
//!   another about a day later;
//! - after a look that failed, another a few minutes later, then less and
//!   less often up to once an hour, until one succeeds: a machine whose
//!   network or clock was not ready when it started does not wait a day, and
//!   one that is only on for a few hours at a time still gets its update;
//! - when the list is asked for and the last look is older than the cooldown
//!   ([`TemplateCatalog::request_refresh`]).
//!
//! A fetched manifest replaces the one served only when all of it holds: the
//! answer is 200, it parses and passes [`Manifest::parse`], its `version` is
//! higher than the one served, and every artwork file it lists is on the
//! machine with the size and MD5 it names. The artwork is gathered in a
//! staging folder; only when all of it is there is it moved into the cache
//! and the manifest written, each file replaced atomically and the manifest
//! last, so a power cut leaves either the old list or the new one. Anything
//! else (no network, an error page, a redirect, an empty body, a truncated
//! download, an older or broken manifest) is logged and changes nothing: a
//! list only shrinks when a newer valid manifest says so.
//!
//! The requests carry nothing that identifies the machine, follow no
//! redirect, and are https only unless the base was named through the
//! environment.

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::App;
use crate::config::write_atomically;

use super::manifest::{Image, MAX_MANIFEST_BYTES, Manifest};
use super::{Active, Origin, TemplateCatalog, is_intact, md5_hex};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
const ARTWORK_TIMEOUT: Duration = Duration::from_secs(60);

/// When the refresher looks. Each delay is picked at random in its range.
#[derive(Debug, Clone)]
pub(crate) struct Schedule {
    /// From the server listening to the first look.
    pub first: RangeInclusive<Duration>,
    /// From a look that got a valid answer to the next.
    pub daily: RangeInclusive<Duration>,
    /// From the first, second, … failed look in a row to the next try. The
    /// last one repeats for as long as the looks fail.
    pub retry: Vec<RangeInclusive<Duration>>,
}

impl Schedule {
    /// A machine's: 30 to 300 seconds after start, then about daily; after a
    /// failure about 2, 5 and 15 minutes later, then within every hour.
    pub fn machine() -> Schedule {
        let seconds = |low: u64, high: u64| Duration::from_secs(low)..=Duration::from_secs(high);
        Schedule {
            first: seconds(30, 300),
            daily: seconds(23 * 3600, 25 * 3600),
            retry: vec![
                seconds(100, 140),
                seconds(250, 350),
                seconds(750, 1050),
                seconds(3000, 3600),
            ],
        }
    }

    /// How long to wait after a look, given how many in a row have failed.
    pub(crate) fn after(&self, failures: usize) -> Duration {
        let retry = failures
            .checked_sub(1)
            .and_then(|step| self.retry.get(step).or(self.retry.last()));
        pick(retry.unwrap_or(&self.daily))
    }
}

fn pick(range: &RangeInclusive<Duration>) -> Duration {
    let low = range.start().as_millis() as u64;
    let high = (range.end().as_millis() as u64).max(low);
    Duration::from_millis(rand::random_range(low..=high))
}

/// How a look for a newer list ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A newer list is stored and served: its version.
    Updated(u64),
    /// What is published is valid and not newer than what is served.
    NotNewer,
    /// No valid answer. Nothing changed, and why.
    Failed(String),
}

/// The background task, on a machine's [`Schedule`].
pub async fn run_refresher(app: Arc<App>) {
    refresh_on(app, Schedule::machine()).await;
}

pub(crate) async fn refresh_on(app: Arc<App>, schedule: Schedule) {
    let catalog = &app.templates;
    if !catalog.is_online() {
        tracing::info!("Template catalog: not looking for updates online");
        return;
    }
    // Nothing wakes this one: see `TemplateCatalog::request_refresh`.
    tokio::time::sleep(pick(&schedule.first)).await;
    let mut failures = 0;
    loop {
        match catalog.check_now(&app).await {
            Outcome::Failed(_) => failures += 1,
            Outcome::Updated(_) | Outcome::NotNewer => failures = 0,
        }
        let wait = schedule.after(failures);
        if failures > 0 {
            tracing::info!("Template catalog: looking again in {} s", wait.as_secs());
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = catalog.wake.notified() => {}
        }
    }
}

/// The client the catalog is fetched with. It follows no redirect: a
/// published file answers 200 itself, and a redirect could lead to another
/// host or down to plain http. With `https_only` it speaks nothing else.
pub(crate) fn http_client(https_only: bool) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| format!("no HTTPS client: {e}"))
}

impl TemplateCatalog {
    /// Look for a newer list once and serve it when it is acceptable. The
    /// list served stays as it is on any failure.
    pub async fn check_now(&self, app: &Arc<App>) -> Outcome {
        self.state.lock().last_look = Some(Instant::now());
        let outcome = self.fetch_newer(app).await.unwrap_or_else(Outcome::Failed);
        match &outcome {
            Outcome::Updated(version) => {
                tracing::info!("Template catalog updated to version {version}");
            }
            Outcome::NotNewer => tracing::info!("Template catalog: nothing newer is published"),
            Outcome::Failed(reason) => {
                tracing::warn!("Template catalog not updated, keeping the current list: {reason}")
            }
        }
        outcome
    }

    async fn fetch_newer(&self, app: &Arc<App>) -> Result<Outcome, String> {
        let (channel, active) = self.current();
        let served = active.map_or(0, |active| active.manifest.version);
        let client = http_client(self.https_only())?;
        let url = format!("{}/{channel}/manifest.json", self.base_url);
        let body = download(&client, &url, MAX_MANIFEST_BYTES as u64, MANIFEST_TIMEOUT).await?;
        let text = String::from_utf8(body).map_err(|_| format!("{url} is not UTF-8"))?;
        // Validating the profiles is CPU work: off the runtime's threads.
        let (manifest, text) = blocking(move || {
            Manifest::parse(&text, channel)
                .map(|manifest| (manifest, text))
                .map_err(|e| format!("{url} is not acceptable: {e}"))
        })
        .await?;
        if manifest.version <= served {
            return Ok(Outcome::NotNewer);
        }

        let version = manifest.version;
        let installed = self.install(app, &client, manifest, text).await;
        // Whatever happened, nothing stays that no cached manifest lists.
        let tidy = app.clone();
        let _ = blocking(move || {
            tidy.templates.tidy_cache();
            Ok(())
        })
        .await;
        installed.map(|()| Outcome::Updated(version))
    }

    /// Gather the artwork of `manifest` in the staging folder, then commit.
    async fn install(
        &self,
        app: &Arc<App>,
        client: &reqwest::Client,
        manifest: Manifest,
        text: String,
    ) -> Result<(), String> {
        let lacking = {
            let app = app.clone();
            let images = manifest.images.clone();
            blocking(move || app.templates.stage_artwork_at_hand(&images)).await?
        };
        for image in lacking {
            let url = format!("{}/images/{}", self.base_url, image.name);
            let bytes = download(client, &url, image.bytes, ARTWORK_TIMEOUT).await?;
            if bytes.len() as u64 != image.bytes || md5_hex(&bytes) != image.md5 {
                return Err(format!("{url} does not have the size and MD5 listed"));
            }
            let target = self.staged_artwork().join(&image.name);
            blocking(move || store(&target, &bytes)).await?;
        }
        let app = app.clone();
        blocking(move || app.templates.commit(&app, manifest, &text)).await
    }

    /// Start an empty staging folder, put in it the artwork the package
    /// already has, and return what is neither there nor in the cache: what
    /// is still to download.
    fn stage_artwork_at_hand(&self, images: &[Image]) -> Result<Vec<Image>, String> {
        let staging = self.staged_artwork();
        // What a look that was cut short left behind.
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)
            .map_err(|e| format!("could not create {}: {e}", staging.display()))?;
        let cache = self.cached_artwork();
        let package = self.snapshot_dir.join("images");
        let mut lacking = Vec::new();
        for image in images {
            if is_intact(&cache.join(&image.name), image) {
                continue;
            }
            let packaged = package.join(&image.name);
            if is_intact(&packaged, image) {
                let bytes = std::fs::read(&packaged).map_err(|e| e.to_string())?;
                store(&staging.join(&image.name), &bytes)?;
            } else {
                lacking.push(image.clone());
            }
        }
        Ok(lacking)
    }

    /// The point of no return: with all its artwork staged or cached, move
    /// the staged files into the cache, store the manifest, make its artwork
    /// servable, then serve it.
    fn commit(&self, app: &App, manifest: Manifest, text: &str) -> Result<(), String> {
        let cache = self.cached_artwork();
        std::fs::create_dir_all(&cache)
            .map_err(|e| format!("could not create {}: {e}", cache.display()))?;
        let staged = std::fs::read_dir(self.staged_artwork()).map_err(|e| e.to_string())?;
        for file in staged.filter_map(Result::ok) {
            let target = cache.join(file.file_name());
            std::fs::rename(file.path(), &target)
                .map_err(|e| format!("could not move artwork to {}: {e}", target.display()))?;
        }
        store(&self.cached_manifest(&manifest.channel), text.as_bytes())?;
        let active = Arc::new(Active {
            manifest,
            origin: Origin::Cache,
        });
        self.publish_artwork(app, &active);
        self.state.lock().active = Some(active);
        Ok(())
    }

    /// Remove the staging folder and every cached artwork file that no
    /// cached manifest lists: what the list just replaced used, and what was
    /// fetched for a manifest that was then refused. The cache folder is
    /// shared by the channels, so another channel's artwork stays.
    fn tidy_cache(&self) {
        let _ = std::fs::remove_dir_all(self.staged_artwork());
        let in_use = self.cached_artwork_in_use();
        let Ok(files) = std::fs::read_dir(self.cached_artwork()) else {
            return;
        };
        for file in files.filter_map(Result::ok) {
            if !in_use.contains(file.file_name().to_string_lossy().as_ref()) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}

fn store(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomically(path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Run file or CPU work off the runtime's threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("the update task failed: {e}"))?
}

/// `GET url`: the body of a 200 answer no larger than `max_bytes`.
async fn download(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let too_large = || format!("{url} is larger than {max_bytes} bytes");
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("{url} could not be fetched: {}", describe(e)))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!(
            "{url} answered HTTP {}",
            response.status().as_u16()
        ));
    }
    if response
        .content_length()
        .is_some_and(|size| size > max_bytes)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("{url} could not be read: {}", describe(e)))?
    {
        if (body.len() + chunk.len()) as u64 > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A reqwest error with its causes; the caller's message names the URL.
fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return "timed out".into();
    }
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}
