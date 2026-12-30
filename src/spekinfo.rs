//! Lets spekinfo, if it is installed, look at the finished FLAC files: it measures their
//! dynamics and finds music that was lossy or upsampled before it came to the disc.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::env;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

/// A line of `spekinfo --scan --json`. It has more, and may get more.
#[derive(Deserialize)]
struct Line {
    file: PathBuf,
    report: Report,
}

#[derive(Clone, Deserialize)]
struct Report {
    verdict: String,
    #[serde(default)]
    reasons: Vec<String>,
    #[serde(default)]
    notes: Vec<String>,
    measured: Measured,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Measured {
    dr: Option<f64>,
    lufs: Option<f64>,
    peak_db: Option<f64>,
}

/// What spekinfo found, one for each file. `None` is a file it could not check.
pub struct Findings(Vec<Option<Report>>);

/// The program at the place from the config, or else an installed one.
pub fn find(chosen: &str) -> Result<PathBuf> {
    let home = env::home_dir().unwrap_or_default();
    let chosen = chosen.trim();
    if !chosen.is_empty() {
        let path = match chosen.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(chosen),
        };
        ensure!(
            path.is_absolute(),
            "spekinfo_path in the config must start with / or ~/: {chosen}"
        );
        ensure!(
            path.is_file(),
            "spekinfo_path in the config is not a program: {}",
            path.display()
        );
        return Ok(path);
    }
    let path = env::var_os("PATH").unwrap_or_default();
    // Apps started from a menu may not have this one in their `PATH`.
    env::split_paths(&path)
        .chain([home.join(".local/bin")])
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join("spekinfo"))
        .find(|program| program.is_file())
        .context("spekinfo is not installed, and the config does not say where it is")
}

/// Checks `files` in `folder`. `None` if it was cancelled.
pub fn check(
    program: &Path,
    folder: &Path,
    files: &[String],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize),
) -> Result<Option<Findings>> {
    let mut child = Command::new(program)
        .args(["--scan", "--json"])
        .args(files)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start {}", program.display()))?;
    let output = child.stdout.take().context("no output")?;
    let mut errors = child.stderr.take().context("no messages")?;
    let errors = thread::spawn(move || {
        let mut text = Vec::new();
        // Best effort: what was read so far is still worth showing.
        let _ = errors.read_to_end(&mut text);
        String::from_utf8_lossy(&text).trim().to_owned()
    });
    let (sender, lines) = channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let mut found = vec![None; files.len()];
    let mut problem = None;
    let mut done = 0;
    progress(0);
    loop {
        if cancel.load(Ordering::Relaxed) {
            // Best effort: it may have ended by itself.
            let _ = child.kill();
            child.wait().context("spekinfo was lost")?;
            return Ok(None);
        }
        // A file can take seconds, "Stop" should not.
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => match serde_json::from_str::<Line>(&line) {
                // The files come in the order in which they are finished.
                Ok(line) => {
                    let place = files.iter().position(|f| line.file.ends_with(f));
                    if let Some(place) = place {
                        found[place] = Some(line.report);
                        done += 1;
                        progress(done);
                    }
                }
                Err(e) => problem = Some(format!("its answer is not understood: {e}")),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().context("spekinfo was lost")?;
    let errors = errors.join().unwrap_or_default();
    if done == 0 {
        match problem {
            Some(problem) => bail!("{problem}"),
            None if errors.is_empty() => bail!("it gave no results: {status}"),
            None => bail!("{errors}"),
        }
    }
    Ok(Some(Findings(found)))
}

/// The names that spekinfo shows in its own window.
fn verdict_name(verdict: &str) -> &str {
    match verdict {
        "Clean" => "Looks lossless",
        "Lossy" => "Fake: was lossy",
        "FakeHiRes" => "Fake hi-res",
        "Unclear" => "Cannot tell",
        "LossyFormat" => "Lossy format",
        other => other,
    }
}

impl Findings {
    /// The mean of the rounded values of the tracks, as DR meters do it.
    fn album_dr(&self) -> Option<f64> {
        let values = self.0.iter().flatten().filter_map(|r| r.measured.dr);
        let values: Vec<f64> = values.map(f64::round).collect();
        (!values.is_empty()).then(|| (values.iter().sum::<f64>() / values.len() as f64).round())
    }

    /// Damage would be a mistake of the rip. Everything else is how the disc was made.
    pub fn has_damage(&self) -> bool {
        self.0.iter().flatten().any(|r| r.verdict == "Damaged")
    }

    /// "spekinfo: album DR9. Looks lossless: 8, Suspicious: 2."
    pub fn summary(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for report in &self.0 {
            let name = report
                .as_ref()
                .map_or("Not checked", |r| verdict_name(&r.verdict));
            match counts.iter_mut().find(|(known, _)| *known == name) {
                Some((_, count)) => *count += 1,
                None => counts.push((name, 1)),
            }
        }
        let counts: Vec<String> = counts.iter().map(|(n, c)| format!("{n}: {c}")).collect();
        let dr = self.album_dr().map(|dr| format!("album DR{dr}. "));
        format!("spekinfo: {}{}.", dr.unwrap_or_default(), counts.join(", "))
    }

    /// For the info file.
    pub fn table(&self) -> String {
        let number = |value: Option<f64>, digits: usize| {
            value.map_or("-".into(), |v| format!("{v:.digits$}"))
        };
        let mut out = String::from("Checked with spekinfo:\n");
        if let Some(dr) = self.album_dr() {
            out += &format!("Album dynamic range: DR{dr}\n");
        }
        out += "\n        DR    LUFS  Peak dB  Verdict\n";
        let mut details = String::new();
        for (i, report) in self.0.iter().enumerate() {
            let n = i + 1;
            let Some(report) = report else {
                out += &format!("{n:>3}  could not be checked\n");
                continue;
            };
            let m = &report.measured;
            out += &format!(
                "{n:>3}  {:>5}  {:>6}  {:>7}  {}\n",
                number(m.dr, 0),
                number(m.lufs, 1),
                number(m.peak_db, 1),
                verdict_name(&report.verdict)
            );
            let reasons = report.reasons.iter().filter(|_| report.verdict != "Clean");
            // The dynamics are in the table already.
            let notes = report.notes.iter().filter(|note| !note.starts_with("DR"));
            for text in reasons.chain(notes) {
                details += &format!("{n:>3}  {text}\n");
            }
        }
        if !details.is_empty() {
            out += &format!("\nDetails:\n{details}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_can_say_where_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let program = tmp.path().join("my-spekinfo");
        std::fs::write(&program, "").unwrap();
        assert_eq!(find(program.to_str().unwrap()).unwrap(), program);
        // No other one is used behind the user's back.
        for wrong in ["/nowhere/spekinfo", "~/nowhere/spekinfo", "spekinfo", "/"] {
            let e = find(wrong).unwrap_err().to_string();
            assert!(e.contains("spekinfo_path"), "{e}");
        }
    }
}
