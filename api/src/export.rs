//! Phase 3 export engine: keyframe-snap cutting, joining and container remux.
//!
//! Everything here is a **stream copy**. Cut points are snapped onto keyframes
//! so no frame is ever re-encoded, which makes an export as fast as the disk or
//! the network will go. Frame-exact cutting (smart-cut) arrives in Phase 4 and
//! will reuse this job machinery.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    extract::{Path as AxPath, Query, State},
    Json,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};

use crate::{
    db::{self, Db},
    media, to_real_path, ApiError, AppState,
};

// ---------------------------------------------------------------- request

#[derive(Clone, Debug, Deserialize)]
pub struct Seg {
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExportRequest {
    pub source: String,
    /// Kept segments in order. Excluded ones are simply absent.
    pub segments: Vec<Seg>,
    /// "merge" - one file; "separate" - one file per segment.
    #[serde(default = "merge")]
    pub mode: String,
    /// Target container extension without the dot. Empty keeps the source's.
    #[serde(default)]
    pub container: String,
    pub output_dir: String,
    #[serde(default)]
    pub basename: String,
    /// Overwrite an existing output instead of refusing.
    #[serde(default)]
    pub overwrite: bool,
    /// Frame-exact cutting: re-encode the partial GOP at each boundary instead
    /// of snapping the cut onto a keyframe.
    #[serde(default)]
    pub exact: bool,
}

// ---------------------------------------------------------------- smart-cut

/// One piece of the output: either copied verbatim or rebuilt.
#[derive(Debug, Clone)]
enum Piece {
    /// Stream-copied straight from the source. The overwhelming majority.
    Copy { start: f64, end: f64 },
    /// Re-encoded because the boundary falls mid-GOP. Seconds at most.
    Encode { start: f64, end: f64 },
}

impl Piece {
    fn span(&self) -> f64 {
        match self {
            Piece::Copy { start, end } | Piece::Encode { start, end } => end - start,
        }
    }
}

/// Splits one kept segment into copy and re-encode pieces.
///
/// A cut can only be stream-copied from a keyframe, so the head of a segment
/// that starts mid-GOP has to be rebuilt up to the next keyframe; likewise the
/// tail from the last keyframe to the requested end. Everything between is
/// copied byte for byte, which is why this stays fast: a two-hour film with
/// three cuts rebuilds a handful of seconds.
fn plan_segment(a: f64, b: f64, kf: &[f64], eps: f64) -> Vec<Piece> {
    if kf.is_empty() {
        return vec![Piece::Encode { start: a, end: b }];
    }
    let k_after = |t: f64| kf.iter().copied().find(|&k| k > t + eps);
    let k_at_or_before = |t: f64| kf.iter().copied().rev().find(|&k| k <= t + eps);

    let starts_clean = k_at_or_before(a)
        .map(|k| (a - k).abs() <= eps)
        .unwrap_or(false);
    let a_next = k_after(a);
    let b_prev = k_at_or_before(b);

    // The whole segment lives inside one GOP: nothing can be copied.
    match (starts_clean, a_next, b_prev) {
        (false, Some(next), _) if next >= b - eps => {
            return vec![Piece::Encode { start: a, end: b }]
        }
        _ => {}
    }

    let mut out = Vec::new();
    let body_start = if starts_clean {
        a
    } else if let Some(next) = a_next {
        out.push(Piece::Encode {
            start: a,
            end: next,
        });
        next
    } else {
        return vec![Piece::Encode { start: a, end: b }];
    };

    let body_end = match b_prev {
        Some(k) if k > body_start + eps => k,
        _ => b,
    };

    if body_end > body_start + eps {
        out.push(Piece::Copy {
            start: body_start,
            end: body_end,
        });
    }
    if b > body_end + eps {
        out.push(Piece::Encode {
            start: body_end,
            end: b,
        });
    }
    out
}

fn merge() -> String {
    "merge".into()
}

// ---------------------------------------------------------------- job state

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapNote {
    pub requested_start: f64,
    pub requested_end: f64,
    pub actual_start: f64,
    pub actual_end: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub source: String,
    pub mode: String,
    /// queued | running | done | failed | cancelled | interrupted
    pub status: String,
    pub progress: f64,
    pub message: String,
    pub outputs: Vec<String>,
    pub started_at: u64,
    pub finished_at: u64,
    pub total_seconds: f64,
    pub snapped: Vec<SnapNote>,
    pub verified: bool,
    /// Queue position: strictly increasing in the order jobs were posted.
    /// Admission goes to the lowest queued `seq`, so the queue is first in,
    /// first out.
    pub seq: u64,
    /// Unfinished `.part` files this job has open. Never sent to clients: it
    /// exists so startup recovery can delete exactly what a stopped job was
    /// writing, and nothing else. Emptied when the job reaches an end state.
    #[serde(skip)]
    pub parts: Vec<String>,
}

impl Job {
    #[cfg(test)]
    pub fn new_for_test(id: &str, status: &str) -> Job {
        let mut j = Job::new(id.to_string(), 1, "src.mp4".into(), "merge".into());
        j.status = status.to_string();
        j
    }

    fn new(id: String, seq: u64, source: String, mode: String) -> Job {
        Job {
            id,
            source,
            mode,
            status: "queued".into(),
            progress: 0.0,
            message: "queued".into(),
            outputs: vec![],
            started_at: now(),
            finished_at: 0,
            total_seconds: 0.0,
            snapped: vec![],
            verified: false,
            seq,
            parts: vec![],
        }
    }
}

static JOB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A fresh job id and its queue position.
///
/// The id used to be `seconds * 1000 + a random u16`, which collides whenever
/// two jobs land within about a minute of each other with unlucky suffixes -
/// and a collision silently replaced the first job in the map while both ran.
/// A batch convert posts dozens at once, which made that a real chance per
/// batch. The sequence number makes ids unique within a run; the timestamp
/// keeps them unique across restarts.
fn next_job() -> (String, u64) {
    let seq = JOB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (format!("{:x}-{:x}", now(), seq), seq)
}

#[derive(Clone)]
pub struct Jobs {
    pub map: Arc<RwLock<HashMap<String, Job>>>,
    /// Running ffmpeg processes, so a job can actually be stopped.
    procs: Arc<Mutex<HashMap<String, tokio::process::Child>>>,
    /// Serialises claiming a run slot. Counting the running jobs and then
    /// marking yourself running has to be one indivisible step, or two jobs
    /// admitted in the same instant both see the same free slot and both take
    /// it.
    admission: Arc<Mutex<()>>,
    /// Woken when a slot frees. Without it every queued job re-checked on a
    /// timer, so a full queue spent its whole wait taking the jobs lock and
    /// counting - 250 queued jobs polling twice a second is 125k comparisons
    /// per second to discover nothing changed.
    slot_free: Arc<tokio::sync::Notify>,
    /// Where job rows and job logs are kept - see `db.rs`.
    db: Db,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Statuses a job never leaves.
fn is_end_state(status: &str) -> bool {
    !db::is_unfinished(status)
}

/// What decides whether a change is worth a database write. Progress and the
/// "waiting - N ahead" text change every second or so and are deliberately
/// absent; the message only counts once the job is over, when it is the
/// outcome.
fn persist_key(j: &Job) -> String {
    format!(
        "{}|{}|{:?}|{:?}|{}|{}|{}",
        j.status,
        j.verified,
        j.outputs,
        j.parts,
        j.total_seconds,
        j.finished_at,
        if is_end_state(&j.status) {
            j.message.as_str()
        } else {
            ""
        },
    )
}

impl Jobs {
    pub fn new(db: Db) -> Jobs {
        Jobs {
            map: Default::default(),
            procs: Default::default(),
            admission: Default::default(),
            slot_free: Default::default(),
            db,
        }
    }

    async fn set<F: FnOnce(&mut Job)>(&self, id: &str, f: F) {
        let changed = {
            let mut m = self.map.write().await;
            let Some(j) = m.get_mut(id) else { return };
            let before = persist_key(j);
            f(j);
            if is_end_state(&j.status) {
                // Finished one way or another: nothing is open any more.
                j.parts.clear();
            }
            (persist_key(j) != before).then(|| j.clone())
        };
        if let Some(job) = changed {
            self.persist(job).await;
        }
    }

    /// Writes one job's row. A job that has ended also prunes the history.
    async fn persist(&self, job: Job) {
        let id = job.id.clone();
        let ended = is_end_state(&job.status);
        let r = self
            .db
            .call(move |c| {
                db::job_save(c, &job)?;
                if ended {
                    db::jobs_prune(c, now())?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = r {
            tracing::warn!("job {id}: could not save its record: {e:?}");
        }
    }

    /// Records a `.part` file this job has just opened, so a restart can clean
    /// it up. Persisted at once: the whole point is that it survives a crash.
    async fn note_part(&self, id: &str, path: String) {
        self.set(id, |j| {
            if !j.parts.contains(&path) {
                j.parts.push(path);
            }
        })
        .await;
    }

    /// One line in a job's log. Lines are shown to people who were never meant
    /// to see the library, so they carry counts, codecs and timings - never a
    /// file name or a path. Use `scrub` on anything that came from outside.
    pub async fn log(&self, id: &str, level: &str, msg: impl Into<String>) {
        self.log_lines(id, level, vec![msg.into()]).await;
    }

    pub async fn log_lines(&self, id: &str, level: &str, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        let (idc, level, ts) = (id.to_string(), level.to_string(), now());
        let r = self
            .db
            .call(move |c| db::job_log_add(c, &idc, ts, &level, &lines))
            .await;
        if let Err(e) = r {
            tracing::warn!("job {id}: could not write its log: {e:?}");
        }
    }

    async fn running_count(&self) -> usize {
        self.map
            .read()
            .await
            .values()
            .filter(|j| j.status == "running")
            .count()
    }
}

/// True for a word that is plainly a filesystem path. Deliberately narrow:
/// ffmpeg's own text is full of slashes that are not paths (`kb/s`, `mp4a / 0x..`).
fn looks_like_path(tok: &str) -> bool {
    let t = tok.trim_start_matches(['\'', '"', '(', '[']);
    let b = t.as_bytes();
    (t.starts_with('/') && t.len() > 1)
        || t.starts_with("./")
        || t.starts_with("../")
        || t.contains('\\')
        || (b.len() >= 3 && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
        || t.matches('/').count() >= 2
        // What is left of a path once its folder has been replaced.
        || (t.contains("<path>") && t.contains('/'))
}

/// Strips file names and paths out of text before it goes in a job log.
///
/// `known` is every path the caller knows is in play (an ffmpeg command line,
/// the source, the destination): each is replaced whole, and so is its file
/// name, which ffmpeg also prints on its own. Whatever path-shaped word is left
/// after that goes too.
pub fn scrub(line: &str, known: &[String]) -> String {
    let mut names: Vec<String> = Vec::new();
    for k in known {
        for piece in k.trim_start_matches("concat:").split('|') {
            if piece.len() >= 3 {
                names.push(piece.to_string());
                if let Some(f) = Path::new(piece).file_name() {
                    let f = f.to_string_lossy().to_string();
                    // A bare extension-less word would eat ordinary text.
                    if f.len() >= 3 && f.contains('.') {
                        names.push(f);
                    }
                }
            }
        }
    }
    // Longest first, so a folder cannot take a bite out of a file inside it.
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut s = line.to_string();
    for n in &names {
        s = s.replace(n.as_str(), "<path>");
    }
    s.split(' ')
        .map(|t| if looks_like_path(t) { "<path>" } else { t })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Holds a queued job until the box has a free slot, and marks it running the
/// moment it claims one.
///
/// Jobs used to be spawned the instant they were posted - "queued" was a label
/// that nothing ever enforced. Batch remux posts one job per file, so picking
/// forty files started forty ffmpeg processes at once, each one streaming a
/// whole file over the same share. The cap is a setting rather than a constant
/// because the right number depends on the box, but the default is 1: this
/// work is I/O bound on a network share, so a second concurrent job does not
/// finish the pair any sooner.
///
/// Returns false if the job was cancelled or cleared while it waited, in which
/// case there is nothing to run.
async fn wait_for_slot(st: &AppState, id: &str) -> bool {
    loop {
        match st.jobs.map.read().await.get(id).map(|j| j.status.clone()) {
            Some(s) if s == "queued" => {}
            // Cancelled while waiting, or the entry is gone.
            _ => return false,
        }

        let limit = st.settings.read().await.max_parallel_jobs.max(1);

        // Registered BEFORE the check, so a job ending between the check and
        // the wait still wakes this one. With first-in-first-out that matters:
        // if the head of the queue misses its wake-up, nobody else may take
        // the slot in its place, and the whole queue idles until the backstop.
        let mut woken = std::pin::pin!(st.jobs.slot_free.notified());
        woken.as_mut().enable();

        let (running, ahead) = {
            let _admit = st.jobs.admission.lock().await;
            let running = st.jobs.running_count().await;
            // First in, first out. Every waiter wakes on the same notification
            // and races for this lock, so without this the order a batch ran in
            // was whichever task the scheduler happened to wake first.
            let ahead = {
                let m = st.jobs.map.read().await;
                let mine = m.get(id).map(|j| j.seq).unwrap_or(0);
                m.values()
                    .filter(|j| j.status == "queued" && j.seq < mine)
                    .count()
            };
            if running < limit && ahead == 0 {
                st.jobs
                    .set(id, |j| {
                        j.status = "running".into();
                        j.message = "starting".into();
                    })
                    .await;
                st.jobs
                    .log(
                        id,
                        "info",
                        format!("admitted: {} of {limit} slot(s) in use", running + 1),
                    )
                    .await;
                // The next in line may fit too (max_parallel_jobs above 1),
                // and it lost the race to this one rather than to the limit.
                st.jobs.slot_free.notify_waiters();
                return true;
            }
            (running, ahead)
        };

        st.jobs
            .set(id, |j| {
                j.message = if ahead > 0 {
                    format!("waiting — {ahead} ahead in the queue")
                } else {
                    format!("waiting — {running} job(s) already running")
                };
            })
            .await;

        // Woken the moment a job ends. The timeout is a backstop only, so a
        // notification lost to a race cannot strand the queue forever.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), woken).await;
    }
}

// ---------------------------------------------------------------- snapping

/// Nearest keyframe to `t`. With no index at all we cannot snap, so the caller
/// falls back to the requested time and ffmpeg will land on the preceding
/// keyframe by itself.
fn nearest(t: f64, kf: &[f64]) -> f64 {
    if kf.is_empty() {
        return t;
    }
    let mut lo = 0usize;
    let mut hi = kf.len() - 1;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if kf[mid] < t {
            lo = mid + 1
        } else {
            hi = mid
        }
    }
    let b = kf[lo];
    let a = kf[lo.saturating_sub(1)];
    if (t - a).abs() <= (b - t).abs() {
        a
    } else {
        b
    }
}

// ---------------------------------------------------------------- audio repair

/// Bitrate to re-encode audio at, in kbps.
///
/// Matched to the source rather than fixed, then floored at 128: AAC to AAC at
/// the source's own bitrate is where a second generation becomes audible, and a
/// 96k track re-encoded at 96k sounds worse than the original for no gain. The
/// floor costs a few percent of file size on a track that is a tenth of the
/// bitrate of the video beside it.
fn audio_kbps(probe: &media::Probe) -> u32 {
    let track = probe.audio.first().map(|a| a.bit_rate).unwrap_or(0);
    let from_track = if track > 0 {
        (track / 1000) as f64
    } else {
        0.0
    };
    let guess = if from_track > 0.0 {
        from_track
    } else if probe.bit_rate > 0 {
        (probe.bit_rate as f64 * 0.12) / 1000.0
    } else {
        192.0
    };
    guess.clamp(128.0, 320.0).round() as u32
}

/// Extra ffmpeg arguments that rebuild a broken audio timeline, or nothing.
///
/// Appended AFTER a `-c copy`, which it overrides for audio alone: video and
/// subtitles stay byte-for-byte copies, and only the audio is decoded and
/// re-encoded. That is the whole cost of this - a 95 minute stereo track is
/// seconds of CPU next to reading the file off the share, so an export stays
/// as fast as the disk.
///
/// `aresample=async=1` is the part that does the repair. Decoding alone would
/// carry the holes through as timestamp jumps; the filter fills them with
/// silence so the output has one continuous, regularly-framed timeline. Where
/// the damage is inside the AAC payload rather than the sample table - frames
/// with an impossible TNS order, or channel elements that were never allocated -
/// the decoder drops those frames and the filter covers them too, which
/// turns a dead player into a few milliseconds of silence.
///
/// Returns an empty vector when the source's audio is sound, so a clean file is
/// never re-encoded and never loses a generation.
fn audio_repair_args(probe: &media::Probe) -> Vec<String> {
    if probe.audio_timeline_ok || probe.audio.is_empty() {
        return Vec::new();
    }
    vec![
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{}k", audio_kbps(probe)),
        "-af".into(),
        "aresample=async=1:min_hard_comp=0.100:first_pts=0".into(),
    ]
}

// ---------------------------------------------------------------- ffmpeg

/// Audio bitstream fixes needed when changing container.
///
/// AAC inside MPEG-TS is ADTS-framed; MP4 needs an AudioSpecificConfig instead.
/// Omitting this is the single most common cause of an MP4 that plays with no
/// sound, and it fails silently, so it is applied whenever it could matter.
fn audio_bsf(src_container: &str, target_ext: &str, audio_codec: &str) -> Option<&'static str> {
    let to_mp4 = matches!(target_ext, "mp4" | "m4v" | "mov");
    if to_mp4 && audio_codec == "aac" && src_container.contains("mpegts") {
        Some("aac_adtstoasc")
    } else {
        None
    }
}

/// ffmpeg infers the muxer from the output extension, and we deliberately write
/// to `<name>.<ext>.part` first so a killed job never leaves a plausible-looking
/// broken file. That hides the real extension, so the muxer must be named.
fn muxer_for(ext: &str) -> &'static str {
    match ext {
        "mkv" => "matroska",
        "ts" | "m2ts" | "mts" => "mpegts",
        "mov" => "mov",
        "webm" => "webm",
        "avi" => "avi",
        "m4v" | "mp4" => "mp4",
        _ => "mp4",
    }
}

fn out_ext(req: &ExportRequest, source: &Path) -> String {
    if !req.container.trim().is_empty() {
        return req.container.trim().trim_start_matches('.').to_lowercase();
    }
    source
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "mp4".into())
}

/// Runs one ffmpeg, streaming `-progress` so the UI has something honest to
/// show on a job that can take minutes over a network share.
async fn run_ffmpeg(
    jobs: &Jobs,
    id: &str,
    args: Vec<String>,
    base_done: f64,
    slice: f64,
    total: f64,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // Everything on the command line that is a path, so the stderr tail can be
    // cleaned of them before it goes in the job log.
    let known: Vec<String> = args.iter().filter(|a| a.contains('/')).cloned().collect();
    // The output is always the last argument. A `.part` one is recorded in the
    // job row before ffmpeg starts, so a crash mid-write leaves a trail.
    if let Some(out) = args.last().filter(|a| a.ends_with(".part")) {
        jobs.note_part(id, out.clone()).await;
    }

    let mut child = tokio::process::Command::new("ffmpeg")
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start ffmpeg: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    jobs.procs.lock().await.insert(id.to_string(), child);

    // stderr is drained in the background: a full pipe buffer would deadlock
    // ffmpeg, and its last lines are the only useful error message.
    let err_handle = tokio::spawn(async move {
        let mut tail = Vec::new();
        if let Some(e) = stderr {
            let mut lines = BufReader::new(e).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tail.push(l);
                if tail.len() > 40 {
                    tail.remove(0);
                }
            }
        }
        tail
    });

    if let Some(out) = stdout {
        let mut lines = BufReader::new(out).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(v) = l.strip_prefix("out_time_us=") {
                if let Ok(us) = v.trim().parse::<f64>() {
                    if total > 0.0 {
                        let frac = (us / 1e6 / total).clamp(0.0, 1.0);
                        jobs.set(id, |j| {
                            j.progress = (base_done + frac * slice).clamp(0.0, 1.0)
                        })
                        .await;
                    }
                }
            }
        }
    }

    let mut child = jobs
        .procs
        .lock()
        .await
        .remove(id)
        .ok_or_else(|| "job was cancelled".to_string())?;
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let tail = err_handle.await.unwrap_or_default();

    if status.success() {
        Ok(())
    } else {
        // The whole tail goes in the job log, not just the last line: the last
        // line is usually `Conversion failed!`, and the reason is above it.
        let mut lines = vec![format!(
            "ffmpeg failed ({status}); the end of its output follows"
        )];
        lines.extend(
            tail.iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| format!("ffmpeg: {}", scrub(l, &known))),
        );
        jobs.log_lines(id, "error", lines).await;
        let msg = tail
            .iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("ffmpeg exited with {status}"));
        Err(msg)
    }
}

/// Duration check on the result. A copy job that silently produced three
/// seconds of video is worse than one that failed outright.
async fn verify(path: &Path, expected: f64) -> (bool, String) {
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .await;
    let Ok(o) = out else {
        return (false, "could not probe the output".into());
    };
    let got: f64 = String::from_utf8_lossy(&o.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0);
    if got <= 0.0 {
        return (
            false,
            "output has no duration - it is probably broken".into(),
        );
    }
    let drift = (got - expected).abs();
    if drift > expected * 0.02 + 1.0 {
        (false, format!("expected ~{expected:.1}s but got {got:.1}s"))
    } else {
        (true, format!("{got:.1}s"))
    }
}

/// Annex-B bitstream filter needed to put a stream into MPEG-TS.
fn ts_bsf(codec: &str) -> Option<&'static str> {
    match codec {
        "h264" => Some("h264_mp4toannexb"),
        "hevc" => Some("hevc_mp4toannexb"),
        _ => None,
    }
}

/// Encoder for rebuilding a boundary fragment.
///
/// libx264/libx265 rather than QSV even where an iGPU exists: parameter
/// fidelity (profile, pixel format, colour) is far more predictable on CPU, the
/// workload is a few seconds of video, and a fragment that does not match its
/// neighbours is worse than one that took two seconds longer to make.
fn fragment_encoder(codec: &str) -> Option<&'static str> {
    match codec {
        "h264" => Some("libx264"),
        "hevc" => Some("libx265"),
        _ => None,
    }
}

/// Builds every piece as MPEG-TS, then concatenates.
///
/// The spike settled this: joining MP4 fragments through the concat demuxer
/// produces a file whose stored timestamps look fine but which throws hundreds
/// of errors on a full decode. MPEG-TS carries SPS/PPS in band for every
/// fragment, so it tolerates the parameter-set differences between a
/// freshly-encoded piece and the original stream. Same measurement, three
/// variants: only the all-TS route decodes clean.
#[allow(clippy::too_many_arguments)]
async fn run_smart_cut(
    st: &AppState,
    jobs: &Jobs,
    id: &str,
    src: &Path,
    probe: &media::Probe,
    segs: &[(f64, f64)],
    kf: &[f64],
    tmp: &Path,
    target: &Path,
    ext: &str,
) -> Result<(f64, usize), String> {
    let _ = st;
    let eps = if probe.fps > 0.0 {
        0.5 / probe.fps
    } else {
        0.02
    };
    let enc = fragment_encoder(&probe.video_codec)
        .ok_or_else(|| format!("{} cannot be frame-exact cut", probe.video_codec))?;
    let bsf = ts_bsf(&probe.video_codec)
        .ok_or_else(|| format!("{} has no MPEG-TS route", probe.video_codec))?;

    let mut pieces: Vec<Piece> = Vec::new();
    for (a, b) in segs {
        pieces.extend(plan_segment(*a, *b, kf, eps));
    }
    let total: f64 = pieces.iter().map(|p| p.span()).sum();
    let reencoded: f64 = pieces
        .iter()
        .filter(|p| matches!(p, Piece::Encode { .. }))
        .map(|p| p.span())
        .sum();

    tracing::info!(
        "smart-cut: {} piece(s), re-encoding {:.2}s of {:.1}s ({:.2}%)",
        pieces.len(),
        reencoded,
        total,
        if total > 0.0 {
            reencoded / total * 100.0
        } else {
            0.0
        }
    );
    jobs.set(id, |j| {
        j.message = format!("frame-exact · rebuilding {reencoded:.1}s of {total:.0}s");
    })
    .await;
    jobs.log(
        id,
        "info",
        format!(
            "smart-cut: {} piece(s), re-encoding {reencoded:.2}s of {total:.1}s",
            pieces.len()
        ),
    )
    .await;

    tokio::fs::create_dir_all(tmp)
        .await
        .map_err(|e| format!("cannot create scratch space: {e}"))?;

    let mut parts: Vec<PathBuf> = Vec::new();
    let mut done = 0.0f64;

    for (i, piece) in pieces.iter().enumerate() {
        let part = tmp.join(format!("p{i:04}.ts"));
        let slice = if total > 0.0 {
            piece.span() / total * 0.85
        } else {
            0.0
        };

        let args: Vec<String> = match piece {
            Piece::Copy { start, end } => {
                let mut v: Vec<String> = vec![
                    "-hide_banner".into(),
                    "-nostdin".into(),
                    "-y".into(),
                    "-ss".into(),
                    format!("{start:.4}"),
                    "-i".into(),
                    src.to_string_lossy().to_string(),
                    "-t".into(),
                    format!("{:.4}", end - start),
                    "-c".into(),
                    "copy".into(),
                    "-bsf:v".into(),
                    bsf.into(),
                ];
                // A copied piece still gets its audio rebuilt when the source's
                // timeline is broken, or the holes would be carried into the TS
                // and straight on into the finished file.
                v.extend(audio_repair_args(probe));
                v.extend([
                    // Without this the copied audio runs past the end of the
                    // video in the same piece; concat then starts the next piece
                    // after the longer stream, leaving a gap in the picture.
                    // Every piece must end when its video ends.
                    "-shortest".into(),
                    "-avoid_negative_ts".into(),
                    "make_zero".into(),
                    "-f".into(),
                    "mpegts".into(),
                    "-progress".into(),
                    "pipe:1".into(),
                    "-nostats".into(),
                    part.to_string_lossy().to_string(),
                ]);
                v
            }
            Piece::Encode { start, end } => {
                // -ss before -i is frame accurate when transcoding: ffmpeg seeks
                // to the preceding keyframe then decodes and discards up to the
                // exact timestamp asked for.
                let mut v: Vec<String> = vec![
                    "-hide_banner".into(),
                    "-nostdin".into(),
                    "-y".into(),
                    "-ss".into(),
                    format!("{start:.4}"),
                    "-i".into(),
                    src.to_string_lossy().to_string(),
                    // Frame count, not duration: -t rounding was adding a frame
                    // at each boundary, and four boundaries is four frames of
                    // drift for no reason.
                    "-frames:v".into(),
                    format!("{}", ((end - start) * probe.fps).round().max(1.0) as i64),
                    "-c:v".into(),
                    enc.into(),
                    "-pix_fmt".into(),
                    if probe.pix_fmt.is_empty() {
                        "yuv420p".into()
                    } else {
                        probe.pix_fmt.clone()
                    },
                ];
                if enc == "libx264" {
                    v.extend([
                        "-crf".into(),
                        "16".into(),
                        "-preset".into(),
                        "medium".into(),
                    ]);
                    if !probe.profile.is_empty() {
                        v.extend(["-profile:v".into(), probe.profile.to_lowercase()]);
                    }
                    // Closed GOP with an IDR at the very first frame, so the
                    // piece can be spliced without borrowing references.
                    v.extend([
                        "-x264-params".into(),
                        "scenecut=0:open-gop=0:min-keyint=1".into(),
                    ]);
                } else {
                    v.extend(["-crf".into(), "18".into(), "-preset".into(), "fast".into()]);
                    v.extend(["-x265-params".into(), "scenecut=0:open-gop=0".into()]);
                }
                if probe.fps > 0.0 {
                    v.extend(["-r".into(), format!("{:.6}", probe.fps)]);
                }
                // Pixel aspect must be carried onto the rebuilt fragment.
                //
                // Plenty of real files have non-square pixels: 854x480 stored
                // with a 1280:1281 sample aspect to display as 16:9 is common,
                // and phone footage is often flagged rather than stored square.
                // A fragment encoded at the default 1:1 is a different shape
                // from the copied pieces either side of it, and the finished
                // file takes the aspect of whichever piece happens to come
                // first - so a cut starting mid-GOP came out subtly stretched.
                //
                // `-aspect` rather than `-vf setsar`: the filter sets the frame
                // property but does not reach the encoder's VUI, so the flag was
                // silently doing nothing. Measured, not assumed.
                if let Some((num, den)) = probe.sar.split_once(':') {
                    if let (Ok(n), Ok(d)) = (num.parse::<u64>(), den.parse::<u64>()) {
                        if n > 0 && d > 0 && n != d && probe.width > 0 && probe.height > 0 {
                            let dar_w = probe.width as u64 * n;
                            let dar_h = probe.height as u64 * d;
                            v.extend(["-aspect".into(), format!("{dar_w}/{dar_h}")]);
                        }
                    }
                }
                // Audio is re-encoded in rebuilt fragments, not copied.
                //
                // A fragment's video is regenerated and starts at zero, but
                // copied audio packets keep the source's presentation times. The
                // join then produced a file whose video ran 119s while its audio
                // spanned the 360s between the two original cut points. Encoding
                // the handful of seconds of audio in a fragment keeps the piece
                // internally consistent; copied pieces are untouched, so this is
                // still a couple of seconds of audio per cut, not a re-encode.
                if probe
                    .audio
                    .first()
                    .map(|a| a.codec == "aac")
                    .unwrap_or(false)
                {
                    // Match the source rather than assuming: a hardcoded rate
                    // either throws away quality on a good source or wastes
                    // bits on a modest one. Only these few seconds are affected.
                    let kbps = if probe.bit_rate > 0 {
                        ((probe.bit_rate as f64 * 0.12) / 1000.0)
                            .round()
                            .clamp(96.0, 320.0) as u32
                    } else {
                        192
                    };
                    v.extend([
                        "-c:a".into(),
                        "aac".into(),
                        "-b:a".into(),
                        format!("{kbps}k"),
                    ]);
                    // Re-encoding alone does not repair a broken timeline - the
                    // holes survive as timestamp jumps. The resampler is what
                    // closes them, so a damaged source needs it here too.
                    if !probe.audio_timeline_ok {
                        v.extend([
                            "-af".into(),
                            "aresample=async=1:min_hard_comp=0.100:first_pts=0".into(),
                        ]);
                    }
                } else {
                    v.extend(["-c:a".into(), "copy".into()]);
                }
                v.extend([
                    "-shortest".into(),
                    "-avoid_negative_ts".into(),
                    "make_zero".into(),
                    "-f".into(),
                    "mpegts".into(),
                    "-progress".into(),
                    "pipe:1".into(),
                    "-nostats".into(),
                    part.to_string_lossy().to_string(),
                ]);
                v
            }
        };

        // Only the rebuilt pieces get a line: a copy is the boring majority,
        // and a long cut list would otherwise fill the log's line budget
        // before the outcome was written.
        if matches!(piece, Piece::Encode { .. }) {
            jobs.log(
                id,
                "info",
                format!(
                    "smart-cut: re-encoding piece {}/{} ({:.2}s)",
                    i + 1,
                    pieces.len(),
                    piece.span()
                ),
            )
            .await;
        }
        run_ffmpeg(jobs, id, args, done, slice, piece.span()).await?;
        done += slice;
        parts.push(part);
    }

    // Join with the concat PROTOCOL, not the demuxer.
    //
    // MPEG-TS is designed to be byte-concatenable: the protocol streams the
    // pieces together and +genpts rebuilds one continuous timeline. The demuxer
    // instead positions each file using the previous one's reported duration -
    // and a TS piece reports its standard 1.4s start offset as part of that, so
    // every join opened a gap and a 119s cut came out 368s long. Same pieces,
    // same flags, entirely different result.
    let part_out = target.with_extension(format!("{ext}.part"));
    let joined_input = format!(
        "concat:{}",
        parts
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("|")
    );
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-y".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-i".into(),
        joined_input,
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-max_interleave_delta".into(),
        "0".into(),
        "-muxdelay".into(),
        "0".into(),
        "-muxpreload".into(),
        "0".into(),
    ];
    if matches!(ext, "mp4" | "m4v" | "mov") {
        args.push("-movflags".into());
        args.push("+faststart".into());
        // Coming out of TS, AAC needs its ADTS framing converted back.
        if probe
            .audio
            .first()
            .map(|a| a.codec == "aac")
            .unwrap_or(false)
        {
            args.push("-bsf:a".into());
            args.push("aac_adtstoasc".into());
        }
    }
    args.push("-f".into());
    args.push(muxer_for(ext).into());
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push(part_out.to_string_lossy().to_string());

    jobs.log(
        id,
        "info",
        format!("smart-cut: joining {} piece(s)", parts.len()),
    )
    .await;
    let r = run_ffmpeg(jobs, id, args, 0.85, 0.15, total).await;
    let _ = tokio::fs::remove_dir_all(tmp).await;
    r?;

    tokio::fs::rename(&part_out, target)
        .await
        .map_err(|_| format!("cannot finalise {}", target.display()))?;

    Ok((
        total,
        pieces
            .iter()
            .filter(|p| matches!(p, Piece::Encode { .. }))
            .count(),
    ))
}

/// Concatenates finished output files into one.
///
/// Used by "safe join" in both cutting modes. Joining complete, independently
/// valid files is more forgiving than asking the muxer to stitch across
/// discontinuities in a single pass.
#[allow(clippy::too_many_arguments)]
async fn join_finished_files(
    jobs: &Jobs,
    id: &str,
    outdir: &Path,
    stem: &str,
    ext: &str,
    parts: &[String],
    overwrite: bool,
    total: f64,
) -> Result<String, String> {
    let joined = outdir.join(format!("{stem}_joined.{ext}"));
    if joined.exists() && !overwrite {
        return Err(format!("{} already exists", joined.display()));
    }
    let list = outdir.join(format!(".{stem}.join.txt"));
    let body: String = parts
        .iter()
        .map(|o| format!("file '{}'\n", o.replace('\'', "'\\''")))
        .collect();
    tokio::fs::write(&list, body)
        .await
        .map_err(|e| format!("cannot write the join list: {e}"))?;

    let part = joined.with_extension(format!("{ext}.part"));
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-y".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list.to_string_lossy().to_string(),
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-max_interleave_delta".into(),
        "0".into(),
        "-muxdelay".into(),
        "0".into(),
        "-muxpreload".into(),
        "0".into(),
    ];
    if matches!(ext, "mp4" | "m4v" | "mov") {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push("-f".into());
    args.push(muxer_for(ext).into());
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push(part.to_string_lossy().to_string());

    let r = run_ffmpeg(jobs, id, args, 0.9, 0.1, total).await;
    let _ = tokio::fs::remove_file(&list).await;
    match r {
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(e)
        }
        Ok(()) => tokio::fs::rename(&part, &joined)
            .await
            .map(|_| joined.to_string_lossy().to_string())
            .map_err(|_| format!("cannot finalise {}", joined.display())),
    }
}

// ---------------------------------------------------------------- the job

async fn run_export(st: AppState, id: String, req: ExportRequest) {
    let jobs = st.jobs.clone();
    // The paths this job is about, for scrubbing messages that mention them.
    let known = vec![req.source.clone(), req.output_dir.trim().to_string()];
    let fail = |msg: String| {
        let jobs = jobs.clone();
        let id = id.clone();
        let known = known.clone();
        async move {
            // msg can carry paths; it goes to the job row and job log, not here.
            tracing::warn!("export {id} failed");
            jobs.log(&id, "error", format!("failed: {}", scrub(&msg, &known)))
                .await;
            jobs.set(&id, |j| {
                j.status = "failed".into();
                j.message = msg;
                j.finished_at = now();
            })
            .await;
        }
    };

    let src = match to_real_path(&st, "", &req.source).await {
        Ok(p) => p,
        Err(_) => return fail("source file not found".into()).await,
    };

    let probe = match media::probe_path(&src).await {
        Ok(p) => p,
        Err(e) => return fail(format!("cannot read the source: {e:?}")).await,
    };

    let kf = media::load_keyframes(&st, &req.source)
        .await
        .unwrap_or_default();
    jobs.log(
        &id,
        "info",
        format!(
            "source: {} {:.1}s, {:.3} fps{}, {} keyframe(s) indexed",
            probe.video_codec,
            probe.duration,
            probe.fps,
            if probe.vfr { " (variable)" } else { "" },
            kf.len()
        ),
    )
    .await;

    // Frame-exact needs a codec with an MPEG-TS route and a constant frame rate;
    // anything else falls back to snapping rather than producing a bad file.
    let exact_ok = req.exact
        && fragment_encoder(&probe.video_codec).is_some()
        && ts_bsf(&probe.video_codec).is_some()
        && !probe.vfr
        && !kf.is_empty();
    if req.exact && !exact_ok {
        jobs.log(
            &id,
            "warn",
            format!(
                "frame-exact unavailable ({}), falling back to keyframe-snap",
                if probe.vfr {
                    "variable frame rate".to_string()
                } else if kf.is_empty() {
                    "no keyframe index".to_string()
                } else {
                    format!("no re-encode route for {}", probe.video_codec)
                }
            ),
        )
        .await;
        tracing::warn!(
            "export {id}: frame-exact unavailable for {} (vfr={}), falling back to keyframe-snap",
            probe.video_codec,
            probe.vfr
        );
    }

    let mut segs = Vec::new();
    let mut notes = Vec::new();
    for s in &req.segments {
        // Exact mode keeps the boundaries the user asked for; snap mode moves
        // them to the nearest keyframe so everything can be copied.
        let (a, b) = if exact_ok {
            (s.start.max(0.0), s.end.min(probe.duration))
        } else {
            let a = nearest(s.start, &kf).max(0.0);
            let b = if (s.end - probe.duration).abs() < 0.05 {
                s.end
            } else {
                nearest(s.end, &kf)
            };
            (a, b)
        };
        if b - a < 0.05 {
            continue;
        }
        notes.push(SnapNote {
            requested_start: s.start,
            requested_end: s.end,
            actual_start: a,
            actual_end: b,
        });
        segs.push((a, b));
    }
    if segs.is_empty() {
        return fail("nothing to export - every segment is excluded or too short".into()).await;
    }

    let total: f64 = segs.iter().map(|(a, b)| b - a).sum();
    let ext = out_ext(&req, &src);
    let stem = if req.basename.trim().is_empty() {
        src.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "output".into())
    } else {
        req.basename.trim().to_string()
    };
    let outdir = PathBuf::from(req.output_dir.trim());

    if let Err(e) = tokio::fs::create_dir_all(&outdir).await {
        return fail(format!("cannot use the output folder: {e}")).await;
    }
    // Writability is checked properly rather than trusting permission bits,
    // which lie on network filesystems.
    let probe_file = outdir.join(".wve-write-test");
    if tokio::fs::write(&probe_file, b"x").await.is_err() {
        return fail(format!("{} is not writable", outdir.display())).await;
    }
    let _ = tokio::fs::remove_file(&probe_file).await;

    let bsf = audio_bsf(
        &probe.container,
        &ext,
        probe.audio.first().map(|a| a.codec.as_str()).unwrap_or(""),
    );

    // Repairing the audio means decoding and re-encoding it, which produces
    // AudioSpecificConfig framing by itself. Running the ADTS conversion on top
    // of that would be converting something already converted, so the two are
    // mutually exclusive.
    let repair = audio_repair_args(&probe);
    let bsf = if repair.is_empty() { bsf } else { None };
    if !repair.is_empty() {
        jobs.log(
            &id,
            "info",
            format!(
                "audio: source timeline over-declares {:.2}s - rebuilding audio at {}k, video still copied",
                probe.audio_timeline_drift, audio_kbps(&probe)
            ),
        )
        .await;
        tracing::info!(
            "export {id}: source audio timeline over-declares {:.2}s - rebuilding audio at {}k, video still copied",
            probe.audio_timeline_drift, audio_kbps(&probe)
        );
    }

    jobs.set(&id, |j| {
        j.status = "running".into();
        j.total_seconds = total;
        j.snapped = notes.clone();
        j.message = format!("copying {:.0}s", total);
    })
    .await;

    jobs.log(
        &id,
        "info",
        format!(
            "plan: {} segment(s), {:.1}s kept, mode {}, {}, container {ext}",
            segs.len(),
            total,
            req.mode,
            if exact_ok {
                "frame-exact"
            } else {
                "keyframe-snap"
            },
        ),
    )
    .await;

    let mut outputs: Vec<String> = Vec::new();

    let result: Result<(), String> = if exact_ok && req.mode == "merge" {
        let target = outdir.join(format!("{stem}_cut.{ext}"));
        if target.exists() && !req.overwrite {
            Err(format!("{} already exists", target.display()))
        } else {
            let tmp = outdir.join(format!(".{stem}.smartcut"));
            match run_smart_cut(
                &st, &jobs, &id, &src, &probe, &segs, &kf, &tmp, &target, &ext,
            )
            .await
            {
                Ok((_dur, frags)) => {
                    tracing::info!("export {id}: frame-exact, {frags} fragment(s) rebuilt");
                    outputs.push(target.to_string_lossy().to_string());
                    Ok(())
                }
                Err(e) => {
                    let _ = tokio::fs::remove_dir_all(&tmp).await;
                    Err(e)
                }
            }
        }
    } else if exact_ok {
        // Frame-exact, one file per segment. Each gets its own TS pipeline, so
        // separate output is no longer stuck with keyframe-snapped starts.
        let mut acc = Ok(());
        for (i, seg) in segs.iter().enumerate() {
            let target = outdir.join(format!("{stem}_seg{:02}.{ext}", i + 1));
            if target.exists() && !req.overwrite {
                acc = Err(format!("{} already exists", target.display()));
                break;
            }
            let tmp = outdir.join(format!(".{stem}.smartcut{i}"));
            let one = [*seg];
            match run_smart_cut(
                &st, &jobs, &id, &src, &probe, &one, &kf, &tmp, &target, &ext,
            )
            .await
            {
                Ok(_) => outputs.push(target.to_string_lossy().to_string()),
                Err(e) => {
                    let _ = tokio::fs::remove_dir_all(&tmp).await;
                    acc = Err(e);
                    break;
                }
            }
        }

        // Safe join keeps its meaning under frame-exact: build complete files,
        // then join those. Otherwise the two buttons would quietly do the same
        // thing whenever exact cutting was on.
        if acc.is_ok() && req.mode == "separate_merge" && outputs.len() > 1 {
            jobs.log(
                &id,
                "info",
                format!("join: {} finished file(s)", outputs.len()),
            )
            .await;
            match join_finished_files(
                &jobs,
                &id,
                &outdir,
                &stem,
                &ext,
                &outputs,
                req.overwrite,
                total,
            )
            .await
            {
                Ok(joined) => {
                    for f in &outputs {
                        let _ = tokio::fs::remove_file(f).await;
                    }
                    outputs.clear();
                    outputs.push(joined);
                }
                Err(e) => acc = Err(e),
            }
        }
        acc
    } else if req.mode == "separate" || req.mode == "separate_merge" {
        let mut acc = Ok(());
        for (i, (a, b)) in segs.iter().enumerate() {
            let target = outdir.join(format!("{stem}_seg{:02}.{ext}", i + 1));
            if target.exists() && !req.overwrite {
                acc = Err(format!("{} already exists", target.display()));
                break;
            }
            let part = target.with_extension(format!("{ext}.part"));
            let mut args: Vec<String> = vec![
                "-hide_banner".into(),
                "-nostdin".into(),
                "-y".into(),
                "-ss".into(),
                format!("{a:.3}"),
                "-i".into(),
                src.to_string_lossy().to_string(),
                "-t".into(),
                format!("{:.3}", b - a),
                "-c".into(),
                "copy".into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
                "-map".into(),
                "0".into(),
                "-map_metadata".into(),
                "0".into(),
            ];
            args.extend(repair.iter().cloned());
            if let Some(f) = bsf {
                args.push("-bsf:a".into());
                args.push(f.into());
            }
            if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
                args.push("-movflags".into());
                args.push("+faststart".into());
            }
            args.push("-f".into());
            args.push(muxer_for(&ext).into());
            args.push("-progress".into());
            args.push("pipe:1".into());
            args.push("-nostats".into());
            args.push(part.to_string_lossy().to_string());

            let base = i as f64 / segs.len() as f64;
            let slice = 1.0 / segs.len() as f64;
            jobs.log(
                &id,
                "info",
                format!("copy: segment {}/{} ({:.2}s)", i + 1, segs.len(), b - a),
            )
            .await;
            if let Err(e) = run_ffmpeg(&jobs, &id, args, base, slice, b - a).await {
                let _ = tokio::fs::remove_file(&part).await;
                acc = Err(e);
                break;
            }
            if tokio::fs::rename(&part, &target).await.is_err() {
                acc = Err(format!("cannot finalise {}", target.display()));
                break;
            }
            outputs.push(target.to_string_lossy().to_string());
        }

        // "separate_merge": join the finished pieces afterwards.
        //
        // A direct concat of byte ranges from one source is faster, but it asks
        // the muxer to stitch across discontinuities in a single pass, and some
        // files come out wrong that way. Writing each piece as a complete,
        // independently valid file and then joining those is slower and uses
        // more disk, but it is markedly more robust - which is exactly the
        // fallback to reach for when a single-file export misbehaves.
        if acc.is_ok() && req.mode == "separate_merge" && outputs.len() > 1 {
            let joined = outdir.join(format!("{stem}_joined.{ext}"));
            if joined.exists() && !req.overwrite {
                acc = Err(format!("{} already exists", joined.display()));
            } else {
                let list = outdir.join(format!(".{stem}.join.txt"));
                let body: String = outputs
                    .iter()
                    .map(|o| format!("file '{}'\n", o.replace('\'', "'\\''")))
                    .collect();
                if tokio::fs::write(&list, body).await.is_err() {
                    acc = Err("cannot write the join list".into());
                } else {
                    let part = joined.with_extension(format!("{ext}.part"));
                    let mut args: Vec<String> = vec![
                        "-hide_banner".into(),
                        "-nostdin".into(),
                        "-y".into(),
                        "-fflags".into(),
                        "+genpts".into(),
                        "-f".into(),
                        "concat".into(),
                        "-safe".into(),
                        "0".into(),
                        "-i".into(),
                        list.to_string_lossy().to_string(),
                        "-c".into(),
                        "copy".into(),
                        "-avoid_negative_ts".into(),
                        "make_zero".into(),
                        "-max_interleave_delta".into(),
                        "0".into(),
                        "-muxdelay".into(),
                        "0".into(),
                        "-muxpreload".into(),
                        "0".into(),
                    ];
                    if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
                        args.push("-movflags".into());
                        args.push("+faststart".into());
                    }
                    args.push("-f".into());
                    args.push(muxer_for(&ext).into());
                    args.push("-progress".into());
                    args.push("pipe:1".into());
                    args.push("-nostats".into());
                    args.push(part.to_string_lossy().to_string());

                    jobs.log(
                        &id,
                        "info",
                        format!("join: {} finished file(s)", outputs.len()),
                    )
                    .await;
                    match run_ffmpeg(&jobs, &id, args, 0.9, 0.1, total).await {
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&part).await;
                            acc = Err(e);
                        }
                        Ok(()) => {
                            if tokio::fs::rename(&part, &joined).await.is_ok() {
                                // The per-segment files were a means to an end -
                                // this mode exists because joining complete files
                                // is more reliable, not because anyone wants the
                                // pieces. Only delete them once the join has
                                // actually succeeded.
                                for f in &outputs {
                                    let _ = tokio::fs::remove_file(f).await;
                                }
                                outputs.clear();
                                outputs.push(joined.to_string_lossy().to_string());
                            } else {
                                acc = Err(format!("cannot finalise {}", joined.display()));
                            }
                        }
                    }
                    let _ = tokio::fs::remove_file(&list).await;
                }
            }
        }
        acc
    } else {
        let target = outdir.join(format!("{stem}_cut.{ext}"));
        if target.exists() && !req.overwrite {
            Err(format!("{} already exists", target.display()))
        } else {
            // The concat demuxer reads byte ranges of the original in place, so
            // the kept sections are never copied to a temp file first. One read,
            // one write - which matters when both are over the network.
            let list = outdir.join(format!(".{stem}.concat.txt"));
            let mut body = String::new();
            for (a, b) in &segs {
                body.push_str(&format!(
                    "file '{}'\ninpoint {a:.3}\noutpoint {b:.3}\n",
                    src.to_string_lossy().replace('\'', "'\\''")
                ));
            }
            let write = tokio::fs::write(&list, body).await;
            if write.is_err() {
                Err("cannot write the concat list".to_string())
            } else {
                let part = target.with_extension(format!("{ext}.part"));
                let mut args: Vec<String> = vec![
                    "-hide_banner".into(),
                    "-nostdin".into(),
                    "-y".into(),
                    // Each concat piece restarts its timestamps, so without
                    // regenerated PTS the muxer sees them go backwards at every
                    // join. That produces a file which plays, but stutters or
                    // desyncs at the cuts in stricter players.
                    "-fflags".into(),
                    "+genpts".into(),
                    "-f".into(),
                    "concat".into(),
                    "-safe".into(),
                    "0".into(),
                    "-i".into(),
                    list.to_string_lossy().to_string(),
                    "-c".into(),
                    "copy".into(),
                    "-avoid_negative_ts".into(),
                    "make_zero".into(),
                    "-max_interleave_delta".into(),
                    "0".into(),
                    "-muxdelay".into(),
                    "0".into(),
                    "-muxpreload".into(),
                    "0".into(),
                ];
                args.extend(repair.iter().cloned());
                if let Some(f) = bsf {
                    args.push("-bsf:a".into());
                    args.push(f.into());
                }
                if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
                    args.push("-movflags".into());
                    args.push("+faststart".into());
                }
                args.push("-f".into());
                args.push(muxer_for(&ext).into());
                args.push("-progress".into());
                args.push("pipe:1".into());
                args.push("-nostats".into());
                args.push(part.to_string_lossy().to_string());

                jobs.log(
                    &id,
                    "info",
                    format!("copy: {} segment(s) in one pass, {:.2}s", segs.len(), total),
                )
                .await;
                let r = run_ffmpeg(&jobs, &id, args, 0.0, 1.0, total).await;
                let _ = tokio::fs::remove_file(&list).await;
                match r {
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&part).await;
                        Err(e)
                    }
                    Ok(()) => match tokio::fs::rename(&part, &target).await {
                        Err(_) => Err(format!("cannot finalise {}", target.display())),
                        Ok(()) => {
                            outputs.push(target.to_string_lossy().to_string());
                            Ok(())
                        }
                    },
                }
            }
        }
    };

    match result {
        Err(e) => {
            let cancelled = e.contains("cancelled");
            if cancelled {
                jobs.log(&id, "warn", "cancelled").await;
            } else {
                let mut known = known.clone();
                known.extend(outputs.iter().cloned());
                jobs.log(&id, "error", format!("failed: {}", scrub(&e, &known)))
                    .await;
            }
            jobs.set(&id, |j| {
                j.status = if cancelled {
                    "cancelled".into()
                } else {
                    "failed".into()
                };
                j.message = e;
                j.finished_at = now();
                j.outputs = outputs.clone();
            })
            .await;
        }
        Ok(()) => {
            let expected = if req.mode == "separate" {
                segs.first().map(|(a, b)| b - a).unwrap_or(total)
            } else {
                // merge and separate_merge both put the whole thing first.
                total
            };
            let (ok, detail) = match outputs.first() {
                Some(f) => verify(Path::new(f), expected).await,
                None => (false, "no output produced".into()),
            };
            tracing::info!(
                "export {id} finished: {} file(s), {:.1}s, verify {}",
                outputs.len(),
                total,
                if ok { "ok" } else { "FAILED" }
            );
            jobs.log(
                &id,
                if ok { "info" } else { "error" },
                format!(
                    "verification: {}",
                    if ok {
                        format!("ok, output is {detail}")
                    } else {
                        detail.clone()
                    }
                ),
            )
            .await;
            jobs.log(
                &id,
                if ok { "info" } else { "error" },
                if ok {
                    format!("done: {} file(s) written", outputs.len())
                } else {
                    "failed: the output did not pass verification".to_string()
                },
            )
            .await;
            jobs.set(&id, |j| {
                j.status = if ok { "done".into() } else { "failed".into() };
                j.progress = 1.0;
                j.verified = ok;
                j.outputs = outputs.clone();
                j.finished_at = now();
                j.message = if ok {
                    format!("{} file(s) written · {detail}", outputs.len())
                } else {
                    format!("output failed verification: {detail}")
                };
            })
            .await;
        }
    }

    // Whatever the outcome. The repaired copy only ever existed so the browser
    // could play a source it refused to decode, and the export reads the
    // ORIGINAL - so once this job is over, nothing needs it. Leaving it behind
    // would put a second copy of every film ever edited on the share.
    //
    // Run on failure and cancellation too, by the user's choice: the file is
    // scratch, and one button press rebuilds it.
    //
    // Deliberately NOT reached by the pre-flight rejections above - an unusable
    // output folder or a segment list that came to nothing never rendered
    // anything, and killing the preview over a typo'd destination the user is
    // about to correct would be gratuitous.
    drop_repair_for(&st, &src).await;
}

/// Startup: marks every job the last process left `queued` or `running` as
/// `interrupted` and deletes the `.part` files that job recorded. Call it once,
/// before the server accepts requests.
pub async fn recover_interrupted(db: &Db) {
    match db.call(|c| db::jobs_recover(c, now())).await {
        Ok(r) if r.jobs > 0 => tracing::warn!(
            "{} job(s) were unfinished when the server last stopped: marked interrupted, {} partial output file(s) removed",
            r.jobs, r.parts_removed
        ),
        Ok(_) => {}
        Err(e) => tracing::error!("could not recover interrupted jobs: {e:?}"),
    }
    if let Err(e) = db.call(|c| db::jobs_prune(c, now())).await {
        tracing::warn!("could not prune the job history: {e:?}");
    }
}

/// Most anyone legitimately queues at once is a batch remux of one folder.
/// Past this, something is looping.
const MAX_PENDING_JOBS: usize = 250;

// ---------------------------------------------------------------- handlers

pub async fn start_export(
    State(st): State<AppState>,
    Json(req): Json<ExportRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if req.segments.is_empty() {
        return Err(ApiError::Bad("no segments to export".into()));
    }
    if req.output_dir.trim().is_empty() {
        return Err(ApiError::Bad(
            "no output folder set - Settings → Export destination".into(),
        ));
    }

    // A ceiling on the queue itself, not just on what runs.
    //
    // The concurrency cap stops the box being overwhelmed, but nothing stopped
    // the LIST growing without bound: a stuck client retrying, or a batch fired
    // twice, could pile up thousands of pending jobs that would then work
    // through one by one for days. Refusing past a sane depth turns that into
    // an error the caller sees immediately.
    {
        let m = st.jobs.map.read().await;
        let pending = m
            .values()
            .filter(|j| j.status == "running" || j.status == "queued")
            .count();
        if pending >= MAX_PENDING_JOBS {
            return Err(ApiError::Bad(format!(
                "{pending} jobs are already queued - wait for those to finish, or cancel some"
            )));
        }
    }

    let (id, seq) = next_job();
    let job = Job::new(id.clone(), seq, req.source.clone(), req.mode.clone());
    st.jobs.map.write().await.insert(id.clone(), job.clone());
    st.jobs.persist(job).await;
    st.jobs
        .log(
            &id,
            "info",
            format!(
                "queued: export, mode {}, {} segment(s){}",
                req.mode,
                req.segments.len(),
                if req.exact {
                    ", frame-exact requested"
                } else {
                    ""
                }
            ),
        )
        .await;
    tracing::info!("export {id} queued ({} segments)", req.segments.len());

    let st2 = st.clone();
    let id2 = id.clone();
    tokio::spawn(async move {
        if !wait_for_slot(&st2, &id2).await {
            return;
        }
        // Run the export in its OWN task so a panic inside it cannot leave the
        // job marked running forever - which would hold a slot and wedge every
        // job queued behind it, with nothing in the UI to explain why.
        let st3 = st2.clone();
        let id3 = id2.clone();
        if tokio::spawn(async move { run_export(st3, id3, req).await })
            .await
            .is_err()
        {
            tracing::error!("export {id2} panicked; releasing its slot");
            st2.jobs
                .log(&id2, "error", "failed: the export task crashed")
                .await;
            st2.jobs
                .set(&id2, |j| {
                    j.status = "failed".into();
                    j.message = "the export task crashed".into();
                    j.finished_at = now();
                })
                .await;
        }
        // Whatever happened - finished, failed, panicked - a slot just freed.
        st2.jobs.slot_free.notify_waiters();
    });

    Ok(Json(serde_json::json!({ "id": id })))
}

#[derive(Deserialize)]
pub struct JobsQuery {
    /// How many finished jobs to return, read from the saved history instead
    /// of the newest 50 in memory. Absent keeps the old behaviour exactly.
    #[serde(default)]
    history: Option<i64>,
}

pub async fn list_jobs(State(st): State<AppState>, Query(q): Query<JobsQuery>) -> Json<Vec<Job>> {
    // Every queued and running job, plus the newest 50 finished ones. A flat
    // "newest 50" cut the OLDEST off first, and in a queue the oldest are the
    // ones running: a batch of more than 50 hid the job in progress, so no
    // client could show its progress, stop it, or even tell the queue was busy.
    let mut v: Vec<Job> = st.jobs.map.read().await.values().cloned().collect();

    if let Some(n) = q.history {
        // The Jobs page: this process's jobs plus whatever the database
        // remembers from before, newest first. Memory wins where both have a
        // job, because only memory has the live progress.
        let n = n.clamp(0, db::JOB_HISTORY_MAX);
        let saved = st
            .db
            .call(move |c| db::jobs_finished(c, n))
            .await
            .unwrap_or_default();
        let have: std::collections::HashSet<String> = v.iter().map(|j| j.id.clone()).collect();
        v.extend(saved.into_iter().filter(|j| !have.contains(&j.id)));
        // `seq` restarts at 1 with the process, so time comes first.
        v.sort_by_key(|j| std::cmp::Reverse((j.started_at, j.seq)));
        let mut finished = 0;
        v.retain(|j| {
            if db::is_unfinished(&j.status) {
                return true;
            }
            finished += 1;
            finished <= n
        });
        return Json(v);
    }

    // Newest first, by queue position: `started_at` is whole seconds, so a
    // batch posted in one second came back in hash-map order.
    v.sort_by_key(|j| std::cmp::Reverse(j.seq));
    let mut finished = 0;
    v.retain(|j| {
        if j.status == "running" || j.status == "queued" {
            return true;
        }
        finished += 1;
        finished <= 50
    });
    Json(v)
}

/// One job's saved log. Works for a job from before the last restart too,
/// since both the row and the lines live in the database.
pub async fn job_log(
    State(st): State<AppState>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let id2 = id.clone();
    let (saved, lines) = st
        .db
        .call(move |c| Ok((db::job_get(c, &id2)?, db::job_log_list(c, &id2)?)))
        .await?;
    let live = st.jobs.map.read().await.get(&id).cloned();
    let Some(job) = live.or(saved) else {
        return Err(ApiError::NotFound);
    };
    Ok(Json(serde_json::json!({ "job": job, "lines": lines })))
}

pub async fn cancel_job(
    State(st): State<AppState>,
    AxPath(id): AxPath<String>,
) -> Json<serde_json::Value> {
    let killed = if let Some(mut c) = st.jobs.procs.lock().await.remove(&id) {
        let _ = c.kill().await;
        true
    } else {
        false
    };
    let was_live = st
        .jobs
        .map
        .read()
        .await
        .get(&id)
        .map(|j| db::is_unfinished(&j.status))
        .unwrap_or(false);
    if was_live {
        st.jobs.log(&id, "warn", "cancelled by the user").await;
    }
    st.jobs
        .set(&id, |j| {
            if j.status == "running" || j.status == "queued" {
                j.status = "cancelled".into();
                j.message = "cancelled".into();
                j.finished_at = now();
            }
        })
        .await;
    st.jobs.slot_free.notify_waiters();
    tracing::info!("export {id} cancelled (process killed: {killed})");
    Json(serde_json::json!({ "ok": true }))
}

pub async fn clear_jobs(State(st): State<AppState>) -> Json<serde_json::Value> {
    let mut m = st.jobs.map.write().await;
    m.retain(|_, j| j.status == "running" || j.status == "queued");
    Json(serde_json::json!({ "ok": true }))
}

// ---------------------------------------------------------------- audio repair

/// Where a file's repaired copy goes: `<stem>_fixed.<ext>` beside the original.
///
/// One function, used by both the write and the delete, so the two can never
/// disagree about the name - a drift there would either orphan every copy or
/// point the delete at a file nobody wrote.
fn repaired_path(src: &Path) -> Option<PathBuf> {
    let stem = src.file_stem()?.to_string_lossy().to_string();
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "mp4".into());
    Some(src.parent()?.join(format!("{stem}_fixed.{ext}")))
}

/// Removes the repaired preview copy of `src`, if this process wrote one.
///
/// The registry check is the safety argument, not an optimisation. Matching on
/// the name alone would also match a `holiday_fixed.mp4` the user made and
/// kept, and deleting that destroys their work. Only paths written by a repair
/// job in this process are eligible, so the worst case after a restart is a
/// leftover file - never a lost one.
async fn drop_repair_for(st: &AppState, src: &Path) {
    let Some(target) = repaired_path(src) else {
        return;
    };
    {
        let mut reg = st.repairs.write().await;
        if !reg.remove(&target) {
            return;
        }
    }
    match tokio::fs::remove_file(&target).await {
        Ok(()) => tracing::info!("removed a repaired preview copy"),
        // Already gone, or the share went away. Either way the registry entry
        // is spent and there is nothing for the caller to do about it.
        Err(e) => tracing::warn!(
            "could not remove a repaired preview copy (kind: {:?})",
            e.kind()
        ),
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct RepairRequest {
    pub source: String,
    /// Overwrite an existing `_fixed` file instead of refusing.
    #[serde(default)]
    pub overwrite: bool,
}

/// Writes a copy of a file with its audio rebuilt, next to the original.
///
/// Fixing the audio at export time keeps new cuts clean, but it does nothing
/// for previewing the source: the player still reads the original, and on Linux
/// still dies on it. This writes the repaired file once so the original becomes
/// playable everywhere - and because it is a sibling named `<name>_fixed.<ext>`
/// rather than a replacement, the original is never touched and nothing has to
/// be trusted about the result before it is seen.
async fn run_repair(st: AppState, id: String, req: RepairRequest) {
    let jobs = st.jobs.clone();
    let known = vec![req.source.clone()];
    let fail = |msg: String| {
        let jobs = jobs.clone();
        let id = id.clone();
        let known = known.clone();
        async move {
            // msg can carry paths; it goes to the job row and job log, not here.
            tracing::warn!("repair {id} failed");
            jobs.log(&id, "error", format!("failed: {}", scrub(&msg, &known)))
                .await;
            jobs.set(&id, |j| {
                j.status = "failed".into();
                j.message = msg;
                j.finished_at = now();
            })
            .await;
        }
    };

    let src = match to_real_path(&st, "", &req.source).await {
        Ok(p) => p,
        Err(_) => return fail("source file not found".into()).await,
    };
    let probe = match media::probe_path(&src).await {
        Ok(p) => p,
        Err(e) => return fail(format!("cannot read the source: {e:?}")).await,
    };
    if probe.audio.is_empty() {
        return fail("this file has no audio track, so there is nothing to repair".into()).await;
    }

    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "mp4".into());
    let target = match repaired_path(&src) {
        Some(t) => t,
        None => return fail("cannot work out where to write the repaired copy".into()).await,
    };
    if target.exists() && !req.overwrite {
        return fail(format!("{} already exists", target.display())).await;
    }

    let kbps = audio_kbps(&probe);
    jobs.set(&id, |j| {
        j.status = "running".into();
        j.total_seconds = probe.duration;
        j.message = format!("rebuilding audio at {kbps}k · video copied");
    })
    .await;
    jobs.log(
        &id,
        "info",
        format!(
            "audio repair: rebuilding {} audio track(s) at {kbps}k over {:.1}s, video copied",
            probe.audio.len(),
            probe.duration
        ),
    )
    .await;

    let part = target.with_extension(format!("{ext}.part"));
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-y".into(),
        "-i".into(),
        src.to_string_lossy().to_string(),
        // Named streams rather than `-map 0`: timecode and data tracks that
        // some cameras leave behind cannot be muxed into MP4 and would fail the
        // whole job. The `?` makes each one optional.
        "-map".into(),
        "0:v?".into(),
        "-map".into(),
        "0:a?".into(),
        "-map".into(),
        "0:s?".into(),
        "-map_metadata".into(),
        "0".into(),
        // Copy everything, then override audio alone. Video is never touched.
        "-c".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{kbps}k"),
        "-af".into(),
        "aresample=async=1:min_hard_comp=0.100:first_pts=0".into(),
    ];
    if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push("-f".into());
    args.push(muxer_for(&ext).into());
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push(part.to_string_lossy().to_string());

    match run_ffmpeg(&jobs, &id, args, 0.0, 1.0, probe.duration).await {
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            let cancelled = e.contains("cancelled");
            if cancelled {
                jobs.log(&id, "warn", "cancelled").await;
            } else {
                jobs.log(&id, "error", format!("failed: {}", scrub(&e, &known)))
                    .await;
            }
            jobs.set(&id, |j| {
                j.status = if cancelled {
                    "cancelled".into()
                } else {
                    "failed".into()
                };
                j.message = e;
                j.finished_at = now();
            })
            .await;
        }
        Ok(()) => {
            if tokio::fs::rename(&part, &target).await.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
                return fail(format!("cannot finalise {}", target.display())).await;
            }
            // Recorded the moment it exists, which is what later licenses an
            // export to delete it. Registered even if verification goes on to
            // fail: the file is on disk either way, and a copy we wrote and
            // cannot vouch for is exactly the one worth clearing away.
            st.repairs.write().await.insert(target.clone());
            let (ok, detail) = verify(&target, probe.duration).await;
            // Whether the repair actually took, read back off the result rather
            // than assumed: the same arithmetic that found the damage says
            // whether it is gone.
            let after = media::probe_path(&target).await.ok();
            let fixed = after.as_ref().map(|p| p.audio_timeline_ok).unwrap_or(false);
            tracing::info!(
                "repair {id} finished: verify {} · audio timeline {}",
                if ok { "ok" } else { "FAILED" },
                if fixed { "clean" } else { "STILL IRREGULAR" }
            );
            jobs.log(
                &id,
                if ok { "info" } else { "error" },
                format!(
                    "verification: {}",
                    if ok {
                        format!("ok, output is {detail}")
                    } else {
                        detail.clone()
                    }
                ),
            )
            .await;
            jobs.log(
                &id,
                if ok && fixed { "info" } else { "warn" },
                format!(
                    "audio timeline after repair: {}",
                    if fixed { "clean" } else { "still irregular" }
                ),
            )
            .await;
            jobs.log(
                &id,
                if ok { "info" } else { "error" },
                if ok {
                    "done: repaired copy written"
                } else {
                    "failed: the repaired copy did not pass verification"
                },
            )
            .await;
            jobs.set(&id, |j| {
                j.status = if ok { "done".into() } else { "failed".into() };
                j.progress = 1.0;
                j.verified = ok && fixed;
                j.outputs = vec![target.to_string_lossy().to_string()];
                j.finished_at = now();
                j.message = if !ok {
                    format!("repaired copy failed verification: {detail}")
                } else if fixed {
                    format!("audio repaired · {detail}")
                } else {
                    format!("written ({detail}), but the audio timeline is still irregular")
                };
            })
            .await;
        }
    }
}

pub async fn start_repair(
    State(st): State<AppState>,
    Json(req): Json<RepairRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if req.source.trim().is_empty() {
        return Err(ApiError::Bad("no source file given".into()));
    }
    // Repairing a repair would stack a third generation of audio onto a file
    // that is already clean, and leave `x_fixed_fixed.mp4` behind to prove it.
    let stem = Path::new(req.source.trim())
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if stem.ends_with("_fixed") {
        return Err(ApiError::Bad(
            "this is already a repaired copy - repair the original instead".into(),
        ));
    }

    {
        let m = st.jobs.map.read().await;
        let pending = m
            .values()
            .filter(|j| j.status == "running" || j.status == "queued")
            .count();
        if pending >= MAX_PENDING_JOBS {
            return Err(ApiError::Bad(format!(
                "{pending} jobs are already queued - wait for those to finish, or cancel some"
            )));
        }
        // One repair per file at a time. Two of these racing would both write
        // the same `.part` and the survivor would be whichever finished last.
        if m.values().any(|j| {
            j.mode == "repair"
                && j.source == req.source
                && (j.status == "running" || j.status == "queued")
        }) {
            return Err(ApiError::Bad("this file is already being repaired".into()));
        }
    }

    let (id, seq) = next_job();
    let job = Job::new(id.clone(), seq, req.source.clone(), "repair".into());
    st.jobs.map.write().await.insert(id.clone(), job.clone());
    st.jobs.persist(job).await;
    st.jobs.log(&id, "info", "queued: audio repair").await;
    tracing::info!("repair {id} queued");

    let st2 = st.clone();
    let id2 = id.clone();
    tokio::spawn(async move {
        // Queued behind exports through the same slot limit: this reads and
        // writes a whole file over the share, which is exactly the work the cap
        // exists to serialise.
        if !wait_for_slot(&st2, &id2).await {
            return;
        }
        let st3 = st2.clone();
        let id3 = id2.clone();
        if tokio::spawn(async move { run_repair(st3, id3, req).await })
            .await
            .is_err()
        {
            tracing::error!("repair {id2} panicked; releasing its slot");
            st2.jobs
                .log(&id2, "error", "failed: the repair task crashed")
                .await;
            st2.jobs
                .set(&id2, |j| {
                    j.status = "failed".into();
                    j.message = "the repair task crashed".into();
                    j.finished_at = now();
                })
                .await;
        }
        st2.jobs.slot_free.notify_waiters();
    });

    Ok(Json(serde_json::json!({ "id": id })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_jobs() -> Jobs {
        let db = Db::open(&std::env::temp_dir().join(format!(
            "veditor-test-jobs-{}-{}.db",
            std::process::id(),
            next_job().1
        )))
        .unwrap();
        Jobs::new(db)
    }

    #[test]
    fn scrub_removes_known_paths_file_names_and_stray_paths() {
        let known = vec![
            "/mnt/media/Holiday 2025/clip one.mp4".to_string(),
            "concat:/mnt/out/.s/p0000.ts|/mnt/out/.s/p0001.ts".to_string(),
        ];
        let l = scrub(
            "Input #0, mov,mp4, from '/mnt/media/Holiday 2025/clip one.mp4':",
            &known,
        );
        assert!(
            !l.contains("Holiday") && !l.contains("clip") && !l.contains("/mnt"),
            "{l}"
        );
        let l = scrub("Opening 'p0000.ts' for reading", &known);
        assert!(!l.contains("p0000"), "{l}");
        let l = scrub("/some/other/place/secret.mkv: Invalid data found", &known);
        assert!(
            !l.contains("secret") && l.contains("Invalid data found"),
            "{l}"
        );
        let l = scrub("C:\\Users\\me\\v.mp4: error", &known);
        assert!(!l.contains("v.mp4"), "{l}");
        // The folder was replaced, the name after it must go too.
        let known = vec!["/mnt/out".to_string()];
        let l = scrub("/mnt/out/x_cut.mp4 already exists", &known);
        assert!(!l.contains("x_cut") && l.contains("already exists"), "{l}");
    }

    #[test]
    fn scrub_leaves_ffmpegs_own_slashes_alone() {
        let l =
            "Stream #0:1: Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 128 kb/s";
        assert_eq!(scrub(l, &[]), l);
        assert_eq!(scrub("Conversion failed!", &[]), "Conversion failed!");
    }

    #[test]
    fn a_job_row_is_only_rewritten_when_something_worth_saving_changed() {
        let mut j = Job::new_for_test("a", "running");
        let k = persist_key(&j);
        j.progress = 0.5;
        j.message = "waiting - 2 ahead".into();
        assert_eq!(
            persist_key(&j),
            k,
            "progress and chatter must not cost a write"
        );
        j.status = "done".into();
        assert_ne!(persist_key(&j), k);
        let done = persist_key(&j);
        j.message = "2 file(s) written".into();
        assert_ne!(
            persist_key(&j),
            done,
            "the outcome message is saved once the job ends"
        );
    }

    /// The bug that started this: a failed ffmpeg shows only `Conversion
    /// failed!`. Here a stand-in ffmpeg dies with a real-looking error, and the
    /// job log must carry it - minus the paths.
    #[tokio::test]
    async fn failed_ffmpeg_puts_its_real_error_in_the_job_log_without_paths() {
        let dir = std::env::temp_dir().join(format!("veditor-test-fakebin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("ffmpeg");
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             echo \"[mpegts @ 0x1] Packet corrupt in /mnt/secret share/film.mp4\" >&2\n\
             echo \"[vost#0:0 @ 0x2] Error submitting a packet to the muxer: Invalid argument\" >&2\n\
             echo \"Conversion failed!\" >&2\n\
             exit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{old}", dir.display()));

        let jobs = fresh_jobs();
        let job = Job::new_for_test("f-1", "running");
        jobs.map.write().await.insert("f-1".into(), job.clone());
        jobs.persist(job).await;

        let args: Vec<String> = [
            "-i",
            "/mnt/secret share/film.mp4",
            "/mnt/out/film_cut.mp4.part",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = run_ffmpeg(&jobs, "f-1", args, 0.0, 1.0, 10.0).await;
        std::env::set_var("PATH", old);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(r.unwrap_err(), "Conversion failed!");
        let lines = jobs.db.call(|c| db::job_log_list(c, "f-1")).await.unwrap();
        let text: Vec<&str> = lines.iter().map(|l| l.msg.as_str()).collect();
        assert!(
            text.iter()
                .any(|l| l.contains("Error submitting a packet to the muxer: Invalid argument")),
            "{text:?}"
        );
        assert!(text.iter().any(|l| l.contains("Conversion failed!")));
        assert!(lines.iter().all(|l| l.level == "error"));
        let all = text.join("\n");
        assert!(
            !all.contains("secret") && !all.contains("film") && !all.contains("/mnt"),
            "{all}"
        );
        // The partial output was recorded in the row, ready for recovery.
        let row = jobs
            .db
            .call(|c| db::job_get(c, "f-1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.parts, ["/mnt/out/film_cut.mp4.part"]);
    }

    #[tokio::test]
    async fn ending_a_job_saves_it_and_forgets_its_open_part_files() {
        let jobs = fresh_jobs();
        let job = Job::new_for_test("e-1", "running");
        jobs.map.write().await.insert("e-1".into(), job.clone());
        jobs.persist(job).await;
        jobs.note_part("e-1", "/o/x.mp4.part".into()).await;
        let row = jobs
            .db
            .call(|c| db::job_get(c, "e-1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.parts.len(), 1);
        jobs.set("e-1", |j| {
            j.status = "failed".into();
            j.message = "boom".into();
            j.finished_at = now();
        })
        .await;
        let row = jobs
            .db
            .call(|c| db::job_get(c, "e-1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(row.message, "boom");
        assert!(row.parts.is_empty());
    }
}
