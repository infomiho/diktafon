//! Model downloads the client starts on its own, so a language is fetched
//! when it is added instead of when a dictation first needs it. The resident
//! daemon keeps serving its current models meanwhile: each download is a
//! separate `diktafond --fetch-models` run, one at a time, and the daemon is
//! only pointed at a selection once all of its files are on disk.

use crate::config;
use crate::transport::ModelSelectionControl;
use anyhow::{Context, Result, ensure};
use diktafon_protocol::ModelSelection;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// Where a selection that is not on disk yet stands. A selection with no
/// state is ready to use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DownloadState {
    /// Queued behind another download.
    Waiting,
    Downloading {
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    /// The fetch gave up. What it downloaded is kept, a retry resumes it.
    Failed,
}

impl DownloadState {
    /// Whole percent downloaded, for a download that is underway.
    pub fn percent(&self) -> Option<u64> {
        match *self {
            DownloadState::Downloading {
                downloaded_bytes,
                total_bytes,
            } if total_bytes > 0 => Some(downloaded_bytes * 100 / total_bytes),
            _ => None,
        }
    }
}

type ProgressSink<'a> = &'a mut dyn FnMut(u64, u64);
type IsDownloaded = Box<dyn Fn(&ModelSelection) -> bool + Send + Sync>;
type Fetch = Box<dyn Fn(&ModelSelection, ProgressSink) -> Result<()> + Send + Sync>;

/// The two things downloading needs from the outside world, injectable so
/// the queue can be tested without a network or a daemon binary.
struct Backend {
    is_downloaded: IsDownloaded,
    fetch: Fetch,
}

struct Job {
    selection: ModelSelection,
    state: DownloadState,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    /// The selection the daemon should switch to once it is downloaded.
    pending_activation: Option<ModelSelection>,
}

impl Queue {
    fn job_mut(&mut self, selection: &ModelSelection) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| &job.selection == selection)
    }

    fn state(&self, selection: &ModelSelection) -> Option<DownloadState> {
        self.jobs
            .iter()
            .find(|job| &job.selection == selection)
            .map(|job| job.state)
    }

    fn next_waiting(&self) -> Option<ModelSelection> {
        self.jobs
            .iter()
            .find(|job| job.state == DownloadState::Waiting)
            .map(|job| job.selection.clone())
    }
}

struct Shared {
    queue: Mutex<Queue>,
    work_arrived: Condvar,
    backend: Backend,
    models: ModelSelectionControl,
    changed: Box<dyn Fn() + Send + Sync>,
}

/// Handle to the download queue, shared by the settings window, the menu
/// bar and the dictation loop.
#[derive(Clone)]
pub struct ModelDownloads {
    shared: Arc<Shared>,
}

impl ModelDownloads {
    /// `daemon_bin` runs the fetches and `changed` is called from the worker
    /// thread whenever a state changes.
    pub fn spawn(
        daemon_bin: Option<PathBuf>,
        models: ModelSelectionControl,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let models_dir = diktafon_protocol::models_dir();
        let backend = Backend {
            is_downloaded: Box::new(move |selection| {
                config::selection_downloaded(&models_dir, selection)
            }),
            fetch: Box::new(move |selection, progress| {
                let bin = daemon_bin.as_deref().context("diktafond was not found")?;
                fetch_with_daemon(bin, selection, progress)
            }),
        };
        Self::with_backend(backend, models, Box::new(changed))
    }

    fn with_backend(
        backend: Backend,
        models: ModelSelectionControl,
        changed: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            work_arrived: Condvar::new(),
            backend,
            models,
            changed,
        });
        thread::spawn({
            let shared = shared.clone();
            move || run_queue(&shared)
        });
        Self { shared }
    }

    /// Queue the selection unless it is on disk or already queued.
    pub fn ensure(&self, selection: &ModelSelection) {
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.state(selection).is_some() || (self.shared.backend.is_downloaded)(selection) {
            return;
        }
        queue.jobs.push(Job {
            selection: selection.clone(),
            state: DownloadState::Waiting,
        });
        drop(queue);
        self.shared.work_arrived.notify_one();
        (self.shared.changed)();
    }

    /// Make `selection` the one the daemon serves: right away when it is on
    /// disk, otherwise as soon as its download finishes.
    pub fn activate(&self, selection: ModelSelection) {
        self.ensure(&selection);
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.state(&selection).is_some() {
            queue.pending_activation = Some(selection);
            return;
        }
        queue.pending_activation = None;
        drop(queue);
        self.shared.models.set(selection);
    }

    /// Put a failed download back in the queue.
    pub fn retry(&self, selection: &ModelSelection) {
        let mut queue = self.shared.queue.lock().unwrap();
        let Some(job) = queue.job_mut(selection) else {
            return;
        };
        if job.state != DownloadState::Failed {
            return;
        }
        job.state = DownloadState::Waiting;
        drop(queue);
        self.shared.work_arrived.notify_one();
        (self.shared.changed)();
    }

    /// `None` when the selection is ready to use.
    pub fn state(&self, selection: &ModelSelection) -> Option<DownloadState> {
        self.shared.queue.lock().unwrap().state(selection)
    }
}

fn run_queue(shared: &Shared) {
    loop {
        let selection = wait_for_work(shared);
        let result = (shared.backend.fetch)(&selection, &mut |downloaded_bytes, total_bytes| {
            let downloading = DownloadState::Downloading {
                downloaded_bytes,
                total_bytes,
            };
            if let Some(job) = shared.queue.lock().unwrap().job_mut(&selection) {
                job.state = downloading;
            }
            (shared.changed)();
        });
        finish_job(shared, &selection, result);
        (shared.changed)();
    }
}

fn wait_for_work(shared: &Shared) -> ModelSelection {
    let mut queue = shared.queue.lock().unwrap();
    loop {
        if let Some(selection) = queue.next_waiting() {
            return selection;
        }
        queue = shared.work_arrived.wait(queue).unwrap();
    }
}

fn finish_job(shared: &Shared, selection: &ModelSelection, result: Result<()>) {
    let mut queue = shared.queue.lock().unwrap();
    if let Err(e) = result {
        eprintln!("downloading models failed: {e:#}");
        if let Some(job) = queue.job_mut(selection) {
            job.state = DownloadState::Failed;
        }
        return;
    }
    queue.jobs.retain(|job| &job.selection != selection);
    if queue.pending_activation.as_ref() == Some(selection) {
        queue.pending_activation = None;
        drop(queue);
        shared.models.set(selection.clone());
    }
}

/// Run `diktafond --fetch-models` and relay its `progress` lines.
fn fetch_with_daemon(bin: &Path, selection: &ModelSelection, progress: ProgressSink) -> Result<()> {
    let mut command = Command::new(bin);
    command.arg("--fetch-models").arg(&selection.transcription);
    if !selection.polishing.is_empty() {
        command.arg(&selection.polishing);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", bin.display()))?;
    let stdout = child.stdout.take().context("fetch output was not piped")?;
    for line in BufReader::new(stdout).lines() {
        if let Some((downloaded_bytes, total_bytes)) = parse_progress(&line?) {
            progress(downloaded_bytes, total_bytes);
        }
    }
    let status = child.wait()?;
    ensure!(
        status.success(),
        "diktafond --fetch-models ended with {status}"
    );
    Ok(())
}

/// `progress <downloaded_bytes> <total_bytes>`, the only line the fetch
/// prints for the client. Anything else is its log.
fn parse_progress(line: &str) -> Option<(u64, u64)> {
    let mut words = line.strip_prefix("progress ")?.split(' ');
    let downloaded_bytes = words.next()?.parse().ok()?;
    let total_bytes = words.next()?.parse().ok()?;
    Some((downloaded_bytes, total_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn selection(transcription: &str) -> ModelSelection {
        ModelSelection {
            transcription: transcription.into(),
            polishing: String::new(),
        }
    }

    /// One scripted step of a fake fetch, sent by the test.
    enum Step {
        Progress(u64, u64),
        Finish(Result<()>),
    }

    struct Harness {
        downloads: ModelDownloads,
        models: ModelSelectionControl,
        steps: mpsc::Sender<Step>,
        on_disk: Arc<Mutex<HashSet<String>>>,
    }

    fn harness() -> Harness {
        let (steps, scripted) = mpsc::channel::<Step>();
        let scripted = Mutex::new(scripted);
        let on_disk = Arc::new(Mutex::new(HashSet::new()));
        let models = ModelSelectionControl::new(selection("resident"));
        let backend = Backend {
            is_downloaded: Box::new({
                let on_disk = on_disk.clone();
                move |selection| on_disk.lock().unwrap().contains(&selection.transcription)
            }),
            fetch: Box::new(move |_, progress| {
                loop {
                    match scripted.lock().unwrap().recv()? {
                        Step::Progress(downloaded, total) => progress(downloaded, total),
                        Step::Finish(result) => return result,
                    }
                }
            }),
        };
        let downloads = ModelDownloads::with_backend(backend, models.clone(), Box::new(|| {}));
        Harness {
            downloads,
            models,
            steps,
            on_disk,
        }
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "condition never held");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_selection_on_disk_is_never_queued() {
        let harness = harness();
        harness.on_disk.lock().unwrap().insert("present".into());
        harness.downloads.ensure(&selection("present"));
        assert_eq!(harness.downloads.state(&selection("present")), None);
    }

    #[test]
    fn downloads_run_one_at_a_time_and_end_ready() {
        let harness = harness();
        let (first, second) = (selection("first"), selection("second"));
        harness.downloads.ensure(&first);
        harness.downloads.ensure(&second);

        harness.steps.send(Step::Progress(25, 100)).unwrap();
        let quarter = DownloadState::Downloading {
            downloaded_bytes: 25,
            total_bytes: 100,
        };
        wait_until(|| harness.downloads.state(&first) == Some(quarter));
        assert_eq!(quarter.percent(), Some(25));
        assert_eq!(
            harness.downloads.state(&second),
            Some(DownloadState::Waiting)
        );

        harness.steps.send(Step::Finish(Ok(()))).unwrap();
        wait_until(|| harness.downloads.state(&first).is_none());
        harness.steps.send(Step::Finish(Ok(()))).unwrap();
        wait_until(|| harness.downloads.state(&second).is_none());
    }

    #[test]
    fn a_failed_download_waits_for_a_retry() {
        let harness = harness();
        let wanted = selection("wanted");
        harness.downloads.ensure(&wanted);
        harness
            .steps
            .send(Step::Finish(Err(anyhow::anyhow!("offline"))))
            .unwrap();
        wait_until(|| harness.downloads.state(&wanted) == Some(DownloadState::Failed));

        harness.downloads.retry(&wanted);
        harness.steps.send(Step::Finish(Ok(()))).unwrap();
        wait_until(|| harness.downloads.state(&wanted).is_none());
    }

    #[test]
    fn the_daemon_switches_only_after_the_download_finishes() {
        let harness = harness();
        let wanted = selection("wanted");
        harness.downloads.activate(wanted.clone());
        assert_eq!(harness.models.get(), selection("resident"));

        harness.steps.send(Step::Finish(Ok(()))).unwrap();
        wait_until(|| harness.models.get() == wanted);
    }

    #[test]
    fn a_downloaded_selection_activates_at_once() {
        let harness = harness();
        harness.on_disk.lock().unwrap().insert("present".into());
        harness.downloads.activate(selection("present"));
        assert_eq!(harness.models.get(), selection("present"));
    }

    #[test]
    fn only_progress_lines_are_parsed() {
        assert_eq!(parse_progress("progress 5 10"), Some((5, 10)));
        assert_eq!(parse_progress("downloading model.gguf (386 MB)..."), None);
        assert_eq!(parse_progress("progress five 10"), None);
    }
}
