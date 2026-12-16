//! Single button process, single miner. Publish complete requests and replies
//! by rename on the same tmpfs already used for the LCD.
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
    time::{Duration, Instant},
};
pub const DIR: &str = "/tmp/mujina-panel";
fn private(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != fs::metadata("/proc/self")?.uid() || meta.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
fn publish(dir: &Path, name: &str, data: &str) -> io::Result<()> {
    let temp = dir.join(format!("{name}.new"));
    fs::write(&temp, data)?;
    fs::rename(temp, dir.join(name))
}
#[allow(dead_code)]
pub fn initialize(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => private(dir)?,
        other => other?,
    }
    for name in ["request", "reply"] {
        match fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}
#[allow(dead_code)]
pub fn process(dir: &Path, handle: impl FnOnce(&str) -> String) -> io::Result<()> {
    let path = dir.join("request");
    if !path.try_exists()? {
        return Ok(());
    }
    let data = fs::read_to_string(&path)?;
    // Claim before dispatch. A cancelled or expired request must not run later.
    fs::remove_file(path)?;
    if let Some((id, cmd)) = data.split_once(' ') {
        if cmd.len() <= 64 && !cmd.contains('\n') {
            publish(dir, "reply", &format!("{id} {}", handle(cmd)))?;
        }
    }
    Ok(())
}
#[allow(dead_code)]
pub fn call(dir: &Path, cmd: &str, timeout: Duration) -> io::Result<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    private(dir)?;
    let id = format!(
        "{}-{} ",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    match fs::remove_file(dir.join("reply")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    publish(dir, "request", &format!("{id}{cmd}"))?;
    let start = Instant::now();
    while start.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(15));
        match fs::read_to_string(dir.join("reply")) {
            Ok(reply) => {
                if let Some(body) = reply.strip_prefix(&id) {
                    return Ok(body.to_owned());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let _ = fs::remove_file(dir.join("request"));
    Err(io::ErrorKind::TimedOut.into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_file_exchange() {
        let dir = std::env::temp_dir().join(format!("panel-test-{}", std::process::id()));
        initialize(&dir).unwrap();
        let wait = Duration::from_secs(2);
        assert_eq!(
            call(&dir, "pause", Duration::ZERO).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        process(&dir, |_| panic!("expired command")).unwrap();
        let root = dir.clone();
        let client = std::thread::spawn(move || call(&root, "current", wait).unwrap());
        let start = Instant::now();
        while !client.is_finished() && start.elapsed() < wait {
            process(&dir, |cmd| {
                assert_eq!(cmd, "current");
                "100 65 0 auto 128 false".into()
            })
            .unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.join().unwrap(), "100 65 0 auto 128 false");
        fs::remove_file(dir.join("reply")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
