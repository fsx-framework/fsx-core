// SPDX-License-Identifier: GPL-3.0-only
//! How long the world's disk takes to make a write durable.
//!
//! Every group of commits ends in one flush, so this time bounds how soon a
//! player's action is answered. A network share or a spinning disk can take
//! a hundred times as long as a local SSD, and nothing else would tell the
//! operator why the server feels slow.

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// From here on the core warns: a busy moment would be felt in play.
pub const SLOW_FLUSH: Duration = Duration::from_millis(10);

const TRIES: usize = 9;

fn probe_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".flush-probe");
    PathBuf::from(name)
}

/// The median time of a small durable write beside the database at `db`,
/// measured on a scratch file that is removed again.
pub fn flush_time(db: &Path) -> std::io::Result<Duration> {
    let path = probe_path(db);
    let measured = measure(&path);
    let removed = std::fs::remove_file(&path);
    let time = measured?;
    removed?;
    Ok(time)
}

fn measure(path: &Path) -> std::io::Result<Duration> {
    let mut file = std::fs::File::create(path)?;
    let mut times = [Duration::ZERO; TRIES];
    for (n, time) in times.iter_mut().enumerate() {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&[n as u8; 4096])?;
        let start = Instant::now();
        file.sync_data()?;
        *time = start.elapsed();
    }
    times.sort_unstable();
    Ok(times[TRIES / 2])
}
