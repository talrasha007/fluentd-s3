use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    config::{self, Config},
    gzip::{self, Encoder},
    invalid,
};

#[derive(Clone)]
pub struct Job {
    pub dir: PathBuf,
    pub key: String,
}

impl Job {
    pub fn file(&self) -> PathBuf {
        self.dir.join("ready.gz")
    }

    fn delete(&self) -> io::Result<()> {
        // Delete the payload first. A crash before metadata cleanup leaves
        // a directory with no payload, which is safe to clean on startup.
        fs::remove_file(self.file())?;
        clean(&self.dir)
    }
}

fn clean(dir: &Path) -> io::Result<()> {
    for name in ["key", "recovering"] {
        if let Err(e) = fs::remove_file(dir.join(name))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    fs::remove_dir(dir)
}

struct Active {
    job: Job,
    window: u64,
    writer: Encoder<File>,
    unflushed: u64,
}

pub struct Spool {
    cfg: Config,
    _lock: File,
    seq: u64,
    active: Option<Active>,
    queue: VecDeque<Job>,
}

impl Spool {
    pub fn open(cfg: Config) -> io::Result<Self> {
        fs::create_dir_all(&cfg.dir)?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cfg.dir.join(".lock"))?;
        lock.try_lock()
            .map_err(|e| io::Error::other(format!("cannot lock DATA_DIR: {e}")))?;
        let mut spool = Self {
            cfg,
            _lock: lock,
            seq: 0,
            active: None,
            queue: VecDeque::new(),
        };
        let mut dirs = Vec::new();
        for item in fs::read_dir(&spool.cfg.dir)? {
            let item = item?;
            let name = item.file_name();
            let Some(number) = name.to_str().and_then(|s| s.strip_prefix("file-")) else {
                continue;
            };
            if number.len() == 20
                && item.file_type()?.is_dir()
                && let Ok(seq) = number.parse::<u64>()
            {
                dirs.push((seq, item.path()));
            }
        }
        dirs.sort_unstable();
        for (seq, dir) in dirs {
            spool.seq = seq;
            if dir.join("active.gz").try_exists()? {
                recover(&dir, spool.cfg.level)?;
            }
            if !dir.join("ready.gz").try_exists()? {
                clean(&dir)?;
                continue;
            }
            let key = fs::read_to_string(dir.join("key"))?;
            if key.is_empty() {
                return Err(invalid("empty stored key"));
            }
            spool.queue.push_back(Job { dir, key });
        }
        spool.trim(spool.cfg.max_files)?;
        Ok(spool)
    }

    pub fn oldest(&self) -> Option<Job> {
        self.queue.front().cloned()
    }

    // The upload may have finished after its entry was evicted.
    pub fn uploaded(&mut self, job: &Job) -> io::Result<()> {
        if self.queue.front().is_some_and(|front| front.dir == job.dir) {
            job.delete()?;
            self.queue.pop_front();
        }
        Ok(())
    }

    fn trim(&mut self, keep: usize) -> io::Result<()> {
        while self.queue.len() > keep {
            let job = &self.queue[0];
            eprintln!(
                "MAX_FILES reached, dropping oldest file {}",
                job.dir.display()
            );
            job.delete()?;
            self.queue.pop_front();
        }
        Ok(())
    }

    fn start(&mut self, now: u64) -> io::Result<()> {
        let key = config::expand(&self.cfg.key, now, &config::uuid()?)?;
        self.trim(self.cfg.max_files - 1)?;
        self.seq += 1;
        let dir = self.cfg.dir.join(format!("file-{:020}", self.seq));
        fs::create_dir(&dir)?;
        let mut meta = File::create_new(dir.join("key"))?;
        meta.write_all(key.as_bytes())?;
        meta.sync_all()?;
        let file = File::create_new(dir.join("active.gz"))?;
        self.active = Some(Active {
            job: Job { dir, key },
            window: now / self.cfg.period,
            writer: Encoder::new(file, self.cfg.level)?,
            unflushed: 0,
        });
        Ok(())
    }

    pub fn append(&mut self, log: &[u8], now: u64) -> io::Result<()> {
        self.roll_time(now)?;
        if self.active.is_none() {
            self.start(now)?;
        }
        let active = self.active.as_mut().unwrap();
        active.writer.write_all(log)?;
        active.unflushed += log.len() as u64;
        if !log.ends_with(b"\n") {
            active.writer.write_all(b"\n")?;
            active.unflushed += 1;
        }
        // Only force a sync flush near the threshold, on ACK, or on timer.
        // Otherwise zlib can compress across many short log records.
        if active.writer.size() + active.unflushed >= self.cfg.max_size {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(active) = &mut self.active
            && active.unflushed != 0
        {
            active.writer.flush()?;
            active.unflushed = 0;
            if active.writer.size() >= self.cfg.max_size {
                self.finish()?;
            }
        }
        Ok(())
    }

    fn roll_time(&mut self, now: u64) -> io::Result<()> {
        if self
            .active
            .as_ref()
            .is_some_and(|a| now / self.cfg.period != a.window)
        {
            self.finish()?;
        }
        Ok(())
    }

    pub fn tick(&mut self, now: u64) -> io::Result<()> {
        self.roll_time(now)?;
        self.flush()
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if let Some(active) = self.active.take() {
            let job = active.job;
            active.writer.finish()?.sync_all()?;
            fs::rename(job.dir.join("active.gz"), job.file())?;
            self.queue.push_back(job);
        }
        Ok(())
    }
}

// A truncated deflate block can yield a partial line. Hold only the suffix
// after the last newline until the next decompressed block arrives.
struct CompleteLines {
    writer: Encoder<File>,
    tail: Vec<u8>,
    written: bool,
}

impl Write for CompleteLines {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        if let Some(last) = buf.iter().rposition(|&b| b == b'\n') {
            self.writer.write_all(&self.tail)?;
            self.tail.clear();
            self.writer.write_all(&buf[..=last])?;
            self.written = true;
            rest = &buf[last + 1..];
        }
        self.tail.extend_from_slice(rest);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

// Re-encode the readable prefix into a separate file. A second crash can
// restart from the original stream until the replacement has been committed.
fn recover(dir: &Path, level: u8) -> io::Result<()> {
    let active = dir.join("active.gz");
    let ready = dir.join("ready.gz");
    let temp = dir.join("recovering");
    if !ready.try_exists()? {
        let mut lines = CompleteLines {
            writer: Encoder::new(File::create(&temp)?, level)?,
            tail: Vec::new(),
            written: false,
        };
        gzip::decode(File::open(&active)?, &mut lines, true)?;
        if lines.written {
            lines.writer.finish()?.sync_all()?;
            fs::rename(temp, ready)?;
            eprintln!("recovered {}", dir.display());
        }
    }
    fs::remove_file(active)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            Self(std::env::temp_dir().join(config::uuid().unwrap()))
        }
        fn config(&self) -> Config {
            Config {
                dir: self.0.clone(),
                listen: "127.0.0.1:0".parse().unwrap(),
                max_files: 8,
                max_size: 1024,
                period: 3600,
                level: 1,
                key: "logs/{HOUR}/{UUID}.gz".into(),
            }
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn contents(job: &Job) -> Vec<u8> {
        let mut bytes = vec![];
        gzip::decode(File::open(job.file()).unwrap(), &mut bytes, false).unwrap();
        bytes
    }

    #[test]
    fn discard_incomplete_tail_and_empty_stream() -> io::Result<()> {
        let tmp = Temp::new();
        let mut s = Spool::open(Config {
            level: 0,
            ..tmp.config()
        })?;
        s.start(0)?;
        drop(s);
        let mut s = Spool::open(tmp.config())?;
        assert!(s.oldest().is_none());
        s.start(1)?;
        let w = &mut s.active.as_mut().unwrap().writer;
        w.write_all(&[b'a'; 40000])?;
        w.write_all(b"\npartial")?;
        w.flush()?;
        drop(s);
        let s = Spool::open(tmp.config())?;
        let data = contents(&s.oldest().unwrap());
        assert_eq!(data.len(), 40001);
        assert!(data.ends_with(b"a\n"));
        Ok(())
    }

    #[test]
    fn idle_boundary_and_newlines() -> io::Result<()> {
        let tmp = Temp::new();
        for period in [60, 3600, 86400] {
            let mut s = Spool::open(Config {
                period,
                ..tmp.config()
            })?;
            s.append(b"one", period - 1)?;
            s.append(b"two\n", period - 1)?;
            s.tick(period - 1)?;
            assert!(s.oldest().is_none());
            s.tick(period)?;
            let job = s.oldest().unwrap();
            assert_eq!(contents(&job), b"one\ntwo\n");
            s.tick(period * 2)?;
            assert_eq!(s.queue.len(), 1);
            s.uploaded(&job)?;
            assert!(!job.dir.exists());
        }
        Ok(())
    }

    #[test]
    fn compressed_size_and_limit() -> io::Result<()> {
        let tmp = Temp::new();
        let mut s = Spool::open(Config {
            max_size: 128,
            max_files: 2,
            ..tmp.config()
        })?;
        s.append(&[b'x'; 4096], 0)?;
        assert!(s.oldest().is_none());
        s.append(&(0..=255).collect::<Vec<u8>>(), 0)?;
        let first = s.oldest().unwrap();
        assert!(first.file().metadata()?.len() >= 128);
        s.append(b"second", 1)?;
        s.append(b"third", 3600)?;
        assert!(!first.dir.exists());
        s.uploaded(&first)?;
        assert_eq!(contents(&s.oldest().unwrap()), b"second\n");
        Ok(())
    }

    #[test]
    fn restart_recovers_active_and_preserves_key() -> io::Result<()> {
        let tmp = Temp::new();
        let mut s = Spool::open(tmp.config())?;
        assert!(Spool::open(tmp.config()).is_err());
        s.append(b"before", 3599)?;
        s.flush()?;
        let key = s.active.as_ref().unwrap().job.key.clone();
        drop(s);
        let mut s = Spool::open(Config {
            key: "new/{UUID}".into(),
            ..tmp.config()
        })?;
        let job = s.oldest().unwrap();
        assert_eq!(job.key, key);
        assert_eq!(contents(&job), b"before\n");
        s.uploaded(&job)?;
        drop(s);
        assert!(Spool::open(tmp.config())?.oldest().is_none());
        Ok(())
    }
}
