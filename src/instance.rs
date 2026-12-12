//! Linux activation shares a process-held lock with socket ownership. Repairing
//! an abandoned socket is safe only while that lock is held.
use gpui_kit::{App, Global};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixDatagram,
    },
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

const SHOW: &[u8] = b"whochats:show:1";
const STARTUP_WAIT: Duration = Duration::from_secs(3);

pub(crate) enum Start {
    Primary(Option<Instance>),
    Activated,
}

pub(crate) struct Instance {
    _lock: File,
    socket: UnixDatagram,
    path: PathBuf,
    identity: (u64, u64),
}
pub(crate) struct Listener(UnixDatagram);
impl Global for Listener {}

impl Instance {
    pub(crate) fn listener(&self) -> io::Result<Listener> {
        self.socket.try_clone().map(Listener)
    }

    pub(crate) fn stop_activation(&self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket() && (metadata.dev(), metadata.ino()) == self.identity
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Never unlink a replacement, and leave the lock file in place: deleting
        // it would let another process lock a different inode at the same path.
        self.stop_activation();
    }
}

pub(crate) fn start() -> io::Result<Start> {
    let Some(profile) = profile()? else {
        // A simulator without a configured workspace creates a fresh temporary
        // profile on every launch; there is no existing profile to activate.
        return Ok(Start::Primary(None));
    };
    start_at(&directory()?, &profile, STARTUP_WAIT)
}

fn profile() -> io::Result<Option<Vec<u8>>> {
    #[cfg(feature = "simulator")]
    {
        std::env::var_os("WHOCHATS_SIMULATOR_DATA_DIR")
            .map(|path| profile_key(b"simulator", Path::new(&path)))
            .transpose()
    }
    #[cfg(not(feature = "simulator"))]
    {
        let state = crate::app::state_file().map_err(io::Error::other)?;
        profile_key(
            b"client",
            state
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )
        .map(Some)
    }
}

fn profile_key(kind: &[u8], directory: &Path) -> io::Result<Vec<u8>> {
    let absolute = std::path::absolute(directory)?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => {
                resolved.push(component.as_os_str());
                match fs::canonicalize(&resolved) {
                    Ok(path) => resolved = path,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    let mut key = kind.to_vec();
    key.push(0);
    key.extend_from_slice(resolved.as_os_str().as_bytes());
    Ok(key)
}

fn directory() -> io::Result<PathBuf> {
    // Linux exposes the current filesystem UID here without platform FFI.
    let uid = fs::metadata("/proc/self")?.uid();
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = base.join(format!("whochats-instances-{uid}"));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Instance directory must be private and owned by this user",
        ));
    }
    Ok(path)
}

fn name(profile: &[u8]) -> String {
    // Stable FNV-1a names keep Unix socket paths short. The complete profile is
    // also checked in the lock file, so a hash collision cannot activate a peer.
    let hash = profile
        .iter()
        .fold(0x6c62272e07bb014262b821756295c58du128, |hash, byte| {
            (hash ^ u128::from(*byte)).wrapping_mul(0x0000000001000000000000000000013b)
        });
    format!("{hash:032x}")
}

fn start_at(directory: &Path, profile: &[u8], wait: Duration) -> io::Result<Start> {
    let stem = name(profile);
    let lock_path = directory.join(format!("{stem}.lock"));
    let socket_path = directory.join(format!("{stem}.sock"));
    if let Ok(metadata) = fs::symlink_metadata(&lock_path)
        && !metadata.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Instance lock is not a regular file",
        ));
    }
    let mut lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    let deadline = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                lock.set_len(0)?;
                lock.rewind()?;
                lock.write_all(profile)?;
                remove_stale_socket(&socket_path)?;
                let socket = UnixDatagram::bind(&socket_path)?;
                socket.set_nonblocking(true)?;
                fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
                let metadata = fs::symlink_metadata(&socket_path)?;
                return Ok(Start::Primary(Some(Instance {
                    _lock: lock,
                    socket,
                    path: socket_path,
                    identity: (metadata.dev(), metadata.ino()),
                })));
            }
            Err(fs::TryLockError::WouldBlock) => {
                lock.rewind()?;
                let mut owner_profile = Vec::new();
                (&mut lock).take(8192).read_to_end(&mut owner_profile)?;
                if owner_profile == profile {
                    let sender = UnixDatagram::unbound()?;
                    sender.set_nonblocking(true)?;
                    match sender.send_to(SHOW, &socket_path) {
                        Ok(_) => return Ok(Start::Activated),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound
                                    | io::ErrorKind::ConnectionRefused
                                    | io::ErrorKind::WouldBlock
                            ) => {}
                        Err(error) => return Err(error),
                    }
                } else if !owner_profile.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Instance name belongs to another profile",
                    ));
                }
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Running instance did not become ready for activation",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to remove a non-socket instance entry",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn requested(socket: &UnixDatagram) -> io::Result<bool> {
    let mut show = false;
    let mut buffer = [0; 64];
    // Coalesce repeat activations and bound each UI tick's work.
    for _ in 0..16 {
        match socket.recv(&mut buffer) {
            Ok(length) => show |= &buffer[..length] == SHOW,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(show)
}

pub(crate) fn install(listener: Listener, cx: &mut App) {
    cx.set_global(listener);
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            cx.update(|cx| match requested(&cx.global::<Listener>().0) {
                Ok(true) => crate::ui::lifecycle::open(cx),
                Ok(false) => {}
                Err(error) => eprintln!("Could not receive instance activation: {error}"),
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::{Arc, Barrier, mpsc},
        thread,
    };

    fn primary(start: Start) -> Instance {
        match start {
            Start::Primary(Some(instance)) => instance,
            _ => panic!("expected a primary instance"),
        }
    }

    #[test]
    fn repeat_launch_queues_activation_and_profiles_stay_separate() {
        let directory = tempfile::tempdir().unwrap();
        let first = primary(start_at(directory.path(), b"client:a", Duration::ZERO).unwrap());
        assert!(matches!(
            start_at(directory.path(), b"client:a", Duration::ZERO).unwrap(),
            Start::Activated
        ));
        assert!(requested(&first.socket).unwrap());
        assert!(!requested(&first.socket).unwrap());
        let simulator =
            primary(start_at(directory.path(), b"simulator:a", Duration::ZERO).unwrap());
        assert!(!requested(&simulator.socket).unwrap());
        let path = first.path.clone();
        drop(first);
        assert!(!path.exists());
        let _replacement =
            primary(start_at(directory.path(), b"client:a", Duration::ZERO).unwrap());
    }

    #[test]
    fn simultaneous_launches_have_one_owner_and_all_others_activate_it() {
        let directory = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(4));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let directory = directory.path().to_owned();
            let barrier = barrier.clone();
            threads.push(thread::spawn(move || {
                barrier.wait();
                start_at(&directory, b"race", Duration::from_secs(1)).unwrap()
            }));
        }
        let mut owners = Vec::new();
        let mut activated = 0;
        for thread in threads {
            match thread.join().unwrap() {
                Start::Primary(Some(instance)) => owners.push(instance),
                Start::Activated => activated += 1,
                Start::Primary(None) => unreachable!(),
            }
        }
        assert_eq!(owners.len(), 1);
        assert_eq!(activated, 3);
        assert!(requested(&owners[0].socket).unwrap());
    }

    #[test]
    fn followers_wait_for_startup_and_shutdown_before_taking_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let profile = b"startup";
        let lock_path = directory.path().join(format!("{}.lock", name(profile)));
        let socket_path = directory.path().join(format!("{}.sock", name(profile)));
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock_path)
            .unwrap();
        lock.try_lock().unwrap();
        lock.write_all(profile).unwrap();
        let (ready, waiting) = mpsc::channel();
        let path = directory.path().to_owned();
        let follower = thread::spawn(move || {
            ready.send(()).unwrap();
            start_at(&path, profile, Duration::from_secs(1)).unwrap()
        });
        waiting.recv().unwrap();
        thread::sleep(Duration::from_millis(50));
        let listener = UnixDatagram::bind(&socket_path).unwrap();
        assert!(matches!(follower.join().unwrap(), Start::Activated));
        let mut buffer = [0; 64];
        let length = listener.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], SHOW);
        drop(listener);
        drop(lock);
        let first = primary(start_at(directory.path(), profile, Duration::ZERO).unwrap());
        let held = first._lock.try_clone().unwrap();
        first.stop_activation();
        drop(first);
        assert!(
            start_at(directory.path(), profile, Duration::ZERO)
                .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
        );
        // The extra descriptor represents the owner's drain phase: the socket
        // is gone, but new backend ownership must wait until the lock is gone.
        drop(held);
        let _next = primary(start_at(directory.path(), profile, Duration::ZERO).unwrap());
    }

    #[test]
    fn stale_sockets_are_repaired_but_regular_files_and_symlinks_are_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{}.sock", name(b"stale")));
        drop(UnixDatagram::bind(&path).unwrap());
        let first = primary(start_at(directory.path(), b"stale", Duration::ZERO).unwrap());
        drop(first);
        fs::write(&path, b"keep me").unwrap();
        assert!(start_at(directory.path(), b"stale", Duration::ZERO).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep me");
        fs::remove_file(&path).unwrap();
        let target = directory.path().join("target");
        fs::write(&target, b"target bytes").unwrap();
        symlink(&target, &path).unwrap();
        assert!(start_at(directory.path(), b"stale", Duration::ZERO).is_err());
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).unwrap(), b"target bytes");
    }

    #[test]
    fn drop_does_not_remove_a_replacement_socket_and_hash_collisions_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let first = primary(start_at(directory.path(), b"replacement", Duration::ZERO).unwrap());
        let path = first.path.clone();
        fs::remove_file(&path).unwrap();
        let replacement = UnixDatagram::bind(&path).unwrap();
        drop(first);
        assert!(path.exists());
        drop(replacement);
        let lock_path = directory
            .path()
            .join(format!("{}.lock", name(b"collision")));
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock_path)
            .unwrap();
        lock.try_lock().unwrap();
        lock.write_all(b"another profile").unwrap();
        assert!(
            start_at(directory.path(), b"collision", Duration::ZERO)
                .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
        );
    }

    #[test]
    fn profile_keys_normalize_aliases_and_isolate_simulator_workspaces() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = directory.path().join("alias");
        symlink(&real, &alias).unwrap();
        assert_eq!(
            profile_key(b"client", &real).unwrap(),
            profile_key(b"client", &alias.join(".")).unwrap()
        );
        assert_ne!(
            profile_key(b"client", &real).unwrap(),
            profile_key(b"simulator", &real).unwrap()
        );
        let new_profile = directory.path().join("new/workspace");
        assert_ne!(
            profile_key(b"simulator", &real).unwrap(),
            profile_key(b"simulator", &new_profile).unwrap()
        );
        assert!(!new_profile.exists());
    }
}
