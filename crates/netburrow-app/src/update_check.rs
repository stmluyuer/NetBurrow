//! Update UI state. Network and package work never block the UI thread.
use std::{cmp::Ordering, sync::mpsc};
pub const REPOSITORY: &str = "https://github.com/stmluyuer/NetBurrow";
pub const RELEASES: &str = "https://github.com/stmluyuer/NetBurrow/releases";
pub const ISSUES: &str = "https://github.com/stmluyuer/NetBurrow/issues/new";

#[derive(Clone, Debug)]
pub struct Release { pub version: String, pub notes: String }
impl Release {
    pub fn download_url(&self) -> String { format!("{REPOSITORY}/releases/download/v{0}/NetBurrow-{0}-win-x64.zip", self.version) }
    pub fn page_url(&self) -> String { format!("{REPOSITORY}/releases/tag/v{}", self.version) }
}
#[derive(Clone, Debug)]
pub struct CheckedRelease {
    pub release: Release,
    pub comparison: Ordering,
    #[cfg(windows)]
    pub signed: super::update_package::SignedRelease,
}

enum Completed {
    Checked(CheckedRelease), Restored(Option<CheckedRelease>), Downloaded,
    #[cfg(windows)]
    Prepared(super::update_package::PreparedUpdate),
}
#[derive(Default, PartialEq, Eq)]
pub enum Activity { #[default] Idle, Checking, Restoring, Downloading, Preparing }

#[derive(Default)]
pub struct UpdateCheck {
    pending: Option<mpsc::Receiver<Result<Completed, String>>>,
    progress: Option<mpsc::Receiver<i16>>,
    pub activity: Activity,
    pub percent: i16,
    pub result: Option<Result<CheckedRelease, String>>,
    pub action_error: Option<String>,
    pub downloaded: bool,
    #[cfg(windows)]
    prepared: Option<super::update_package::PreparedUpdate>,
}
impl UpdateCheck {
    pub fn is_checking(&self) -> bool { self.activity == Activity::Checking }
    pub fn is_busy(&self) -> bool { self.pending.is_some() }
    pub fn newer_release(&self) -> Option<&Release> {
        self.result.as_ref()?.as_ref().ok().filter(|r| r.comparison == Ordering::Greater).map(|r| &r.release)
    }
    fn checked(&self) -> Option<CheckedRelease> { self.result.as_ref()?.as_ref().ok().cloned() }
    fn work(&mut self, activity: Activity, work: impl FnOnce() -> Result<Completed, String> + Send + 'static) {
        if self.is_busy() { return; }
        let (sender, receiver) = mpsc::channel();
        match std::thread::Builder::new().name("netburrow-update".into()).spawn(move || { let _ = sender.send(work()); }) {
            Ok(_) => { self.pending = Some(receiver); self.activity = activity; self.action_error = None; }
            Err(error) => self.action_error = Some(error.to_string()),
        }
    }
    pub fn begin(&mut self) {
        self.work(Activity::Checking, || {
            #[cfg(windows)] { super::update_package::check().map(Completed::Checked) }
            #[cfg(not(windows))] { Err("Updates require Windows".into()) }
        });
    }
    pub fn restore(&mut self) {
        self.work(Activity::Restoring, || {
            #[cfg(windows)] { super::update_package::restore().map(Completed::Restored) }
            #[cfg(not(windows))] { Ok(Completed::Restored(None)) }
        });
    }
    pub fn download(&mut self) {
        if self.is_busy() { return; }
        let Some(checked) = self.checked().filter(|c| c.comparison == Ordering::Greater) else { return; };
        let (sender, receiver) = mpsc::channel();
        self.progress = Some(receiver);
        self.percent = 0;
        self.work(Activity::Downloading, move || {
            #[cfg(windows)] { super::update_package::download(&checked, sender)?; Ok(Completed::Downloaded) }
            #[cfg(not(windows))] { let _ = (checked, sender); Err("Updates require Windows".into()) }
        });
    }
    pub fn prepare_install(&mut self) {
        if self.is_busy() || !self.downloaded { return; }
        let Some(checked) = self.checked() else { return; };
        self.work(Activity::Preparing, move || {
            #[cfg(windows)] { super::update_package::prepare(&checked).map(Completed::Prepared) }
            #[cfg(not(windows))] { let _ = checked; Err("Updates require Windows".into()) }
        });
    }
    #[cfg(windows)]
    pub fn take_prepared(&mut self) -> Option<super::update_package::PreparedUpdate> { self.prepared.take() }
    pub fn poll(&mut self) {
        if let Some(progress) = &self.progress { for percent in progress.try_iter() { self.percent = percent.clamp(0, 100); } }
        let Some(receiver) = &self.pending else { return; };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(netburrow_core::text!("更新操作中断，请重试", "Update interrupted; try again").into()),
        };
        self.pending = None;
        self.progress = None;
        match result {
            Ok(Completed::Checked(checked)) => {
                if !self.downloaded || self.newer_release().is_none_or(|old| old.version != checked.release.version) { self.downloaded = false; }
                self.result = Some(Ok(checked));
            }
            Ok(Completed::Restored(Some(checked))) => { self.result = Some(Ok(checked)); self.downloaded = true; }
            Ok(Completed::Restored(None)) => {}
            Ok(Completed::Downloaded) => { self.downloaded = true; self.percent = 100; }
            #[cfg(windows)]
            Ok(Completed::Prepared(prepared)) => self.prepared = Some(prepared),
            Err(error) => {
                if self.activity == Activity::Checking && self.result.is_none() { self.result = Some(Err(error)); }
                else { self.action_error = Some(error); }
                if self.activity == Activity::Preparing { self.downloaded = false; }
            }
        }
        self.activity = Activity::Idle;
    }
}
