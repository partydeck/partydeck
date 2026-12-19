use anyhow::Result;
use nix::unistd::{dup, dup2_stderr, dup2_stdout, pipe, read};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::fd::{AsFd, OwnedFd},
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

fn pump(
    reader: OwnedFd,
    terminal: OwnedFd,
    log: Arc<Mutex<File>>,
    prefix: &'static [u8],
) -> Result<()> {
    let mut terminal = File::from(terminal);
    let mut buf = [0; 8192];
    let mut line_start = true;

    loop {
        let n = read(&reader, &mut buf)?;
        if n == 0 {
            break;
        }

        terminal.write_all(&buf[..n])?;

        let mut log = log
            .lock()
            .map_err(|_| anyhow::anyhow!("log lock poisoned"))?;
        for line in buf[..n].split_inclusive(|&b| b == b'\n') {
            if line_start {
                log.write_all(prefix)?;
            }
            log.write_all(line)?;
            line_start = line.ends_with(b"\n");
        }
    }

    Ok(())
}

pub fn init_logging_dup(path: impl AsRef<Path>) -> Result<()> {
    let log = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?,
    ));

    io::stdout().flush()?;
    io::stderr().flush()?;

    let out = dup(io::stdout().as_fd())?;
    let err = dup(io::stderr().as_fd())?;
    let (out_r, out_w) = pipe()?;
    let (err_r, err_w) = pipe()?;

    dup2_stdout(&out_w)?;
    dup2_stderr(&err_w)?;
    drop(out_w);
    drop(err_w);

    let log_clone = Arc::clone(&log);
    thread::spawn(move || {
        let _ = pump(out_r, out, log_clone, b"Out: ");
    });

    let log_clone = Arc::clone(&log);
    thread::spawn(move || {
        let _ = pump(err_r, err, log_clone, b"Err: ");
    });

    println!("Logging started at {}", time::OffsetDateTime::now_utc());
    println!("Local: {:?}", time::OffsetDateTime::now_local());

    Ok(())
}
