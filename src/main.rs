mod config;
mod forward;
mod gzip;
mod s3;
mod spool;

use std::{
    io::{self, BufRead, BufReader},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use config::Config;
use s3::S3;
use spool::Spool;

type Shared = Arc<Mutex<Spool>>;
static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// After an I/O failure the current encoder may be unusable. Leave the file
// for crash recovery and let the supervisor restart with a fresh encoder.
fn disk(result: io::Result<()>) {
    if let Err(e) = result {
        eprintln!("spool error: {e}");
        std::process::exit(1);
    }
}

fn receive(socket: TcpStream, spool: &Shared) -> io::Result<()> {
    let mut reader = BufReader::new(socket);
    while !STOP.load(Ordering::Relaxed) && !reader.fill_buf()?.is_empty() {
        let batch = forward::read(&mut reader)?;
        {
            let mut s = spool.lock().unwrap();
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            for log in batch.logs {
                disk(s.append(&log, now()));
            }
            if batch.chunk.is_some() {
                disk(s.flush());
            }
        }
        if let Some(chunk) = batch.chunk {
            forward::ack(reader.get_mut(), &chunk)?;
        }
    }
    Ok(())
}

fn upload(spool: Shared, s3: S3) {
    let mut delay = 1;
    while !STOP.load(Ordering::Relaxed) {
        let next = spool.lock().unwrap().oldest();
        let Some(job) = next else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };
        // The spool lock must never span a network request or retry delay.
        match s3.put(&job) {
            Ok(()) => {
                disk(spool.lock().unwrap().uploaded(&job));
                delay = 1;
            }
            Err(e) => {
                eprintln!("{}: {e}, retry in {delay}s", job.dir.display());
                thread::sleep(Duration::from_secs(delay));
                delay = (delay * 2).min(60);
            }
        }
    }
}

fn main() -> io::Result<()> {
    let cfg = Config::load()?;
    let s3 = S3::load()?;
    // SIGINT and SIGTERM on Linux and macOS. The handler only sets a flag.
    unsafe {
        for sig in [2, 15] {
            if signal(sig, stop) == usize::MAX {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let addr = cfg.listen;
    let spool = Arc::new(Mutex::new(Spool::open(cfg)?));
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    eprintln!("listening on {}", listener.local_addr()?);
    let queue = spool.clone();
    let worker = thread::spawn(move || upload(queue, s3));
    let mut last_tick = Instant::now();
    let mut clients = Vec::<thread::JoinHandle<()>>::new();
    while !STOP.load(Ordering::Relaxed) {
        if last_tick.elapsed() >= Duration::from_secs(1) {
            if worker.is_finished() {
                return Err(io::Error::other("upload worker stopped"));
            }
            spool.lock().unwrap().tick(now())?;
            last_tick = Instant::now();
        }
        match listener.accept() {
            Ok((socket, peer)) => {
                clients.retain(|t| !t.is_finished());
                if clients.len() >= 64 {
                    eprintln!("connection limit reached, closing {peer}");
                    continue;
                }
                let s = spool.clone();
                clients.push(thread::Builder::new().spawn(move || {
                    if let Err(e) = receive(socket, &s) {
                        eprintln!("{peer}: {e}");
                    }
                })?);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    spool.lock().unwrap().finish()
}
