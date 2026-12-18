//! Looking online for a newer template list.
//!
//! A background task, never a request, does the fetching: once a while after
//! the server listens, about once a day after that, and when the list was
//! asked for and the last look is older than the cooldown
//! ([`TemplateCatalog::request_refresh`]).
//!
//! A fetched manifest replaces the one served only when all of it holds: the
//! answer is 200, it parses and passes [`Manifest::parse`], its `version` is
//! higher than the one served, and every artwork file it lists is on the
//! machine with the size and MD5 it names. Only then is it written to the
//! cache, artwork first and the manifest last, each file replaced atomically,
//! so a power cut leaves either the old list or the new one. Anything else
//! (no network, an error page, an empty body, a truncated download, an older
//! or broken manifest) is logged and changes nothing: a list only shrinks
//! when a newer valid manifest says so.
//!
//! The requests carry nothing that identifies the machine.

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
/// Seconds between the server listening and the first look, picked at random
/// so machines that start together (after a power cut) do not ask together.
const FIRST_CHECK_SECONDS: RangeInclusive<u64> = 30..=300;
/// Seconds between looks: a day, give or take an hour.
const DAILY_CHECK_SECONDS: RangeInclusive<u64> = 23 * 3600..=25 * 3600;

/// How a look for a newer list ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A newer list is stored and served: its version.
    Updated(u64),
    /// What is published is not newer than what is served.
    NotNewer,
    /// Nothing changed, and why.
    Failed(String),
}

/// The background task: look for a newer list after a random delay, then
/// about daily, and whenever [`TemplateCatalog::request_refresh`] asks.
pub async fn run_refresher(app: Arc<App>) {
    let catalog = &app.templates;
    if !catalog.is_online() {
        tracing::info!("Template catalog: not looking for updates online");
        return;
    }
    let mut wait = Duration::from_secs(rand::random_range(FIRST_CHECK_SECONDS));
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = catalog.wake.notified() => {}
        }
        catalog.check_now(&app).await;
        wait = Duration::from_secs(rand::random_range(DAILY_CHECK_SECONDS));
    }
}

impl TemplateCatalog {
    /// Look for a newer list once and serve it when it is acceptable. The
    /// list served stays as it is on any failure.
    pub async fn check_now(&self, app: &Arc<App>) -> Outcome {
        self.state.lock().last_check = Some(Instant::now());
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
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| format!("no HTTPS client: {e}"))?;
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

        let lacking = {
            let app = app.clone();
            let images = manifest.images.clone();
            blocking(move || app.templates.gather_artwork(&images)).await?
        };
        for image in lacking {
            let url = format!("{}/images/{}", self.base_url, image.name);
            let bytes = download(&client, &url, image.bytes, ARTWORK_TIMEOUT).await?;
            if bytes.len() as u64 != image.bytes || md5_hex(&bytes) != image.md5 {
                return Err(format!("{url} does not have the size and MD5 listed"));
            }
            let target = self.cached_artwork().join(&image.name);
            blocking(move || store(&target, &bytes)).await?;
        }

        let version = manifest.version;
        let app = app.clone();
        blocking(move || app.templates.commit(&app, manifest, &text)).await?;
        Ok(Outcome::Updated(version))
    }

    /// Bring into the cache the artwork the machine already has (the cache's
    /// own, the package's) and return what is still to download.
    fn gather_artwork(&self, images: &[Image]) -> Result<Vec<Image>, String> {
        let cache = self.cached_artwork();
        let package = self.snapshot_dir.join("images");
        let mut lacking = Vec::new();
        for image in images {
            let cached = cache.join(&image.name);
            if is_intact(&cached, image) {
                continue;
            }
            let packaged = package.join(&image.name);
            if is_intact(&packaged, image) {
                let bytes = std::fs::read(&packaged).map_err(|e| e.to_string())?;
                store(&cached, &bytes)?;
            } else {
                lacking.push(image.clone());
            }
        }
        Ok(lacking)
    }

    /// The point of no return: with its artwork in the cache, store the
    /// manifest, make its artwork servable, then serve it.
    fn commit(&self, app: &App, manifest: Manifest, text: &str) -> Result<(), String> {
        store(&self.cached_manifest(&manifest.channel), text.as_bytes())?;
        let active = Arc::new(Active {
            manifest,
            origin: Origin::Cache,
        });
        self.publish_artwork(app, &active);
        self.state.lock().active = Some(active.clone());
        // Artwork of the list this one replaced.
        if let Ok(entries) = std::fs::read_dir(self.cached_artwork()) {
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().to_string();
                if !active
                    .manifest
                    .images
                    .iter()
                    .any(|image| image.name == name)
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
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
