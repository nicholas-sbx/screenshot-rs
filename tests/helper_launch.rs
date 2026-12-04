//! The real launch paths, with harmless stand-ins instead of a desktop, portal or encoder.
use flatshot::{record, util};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

fn diagnose_helper_launch() -> String {
    // Never inspect the developer's desktop, configuration or tray socket.
    let home = std::env::temp_dir().join(format!("flatshot-helper-test-{}", util::random_hex(12)));
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let report = Command::new(env!("CARGO_BIN_EXE_flatshot-rs"))
        .arg("--diagnose")
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .env("XDG_DATA_DIRS", &home)
        .env("PATH", &home)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
        .output()
        .unwrap();
    fs::remove_dir_all(home).unwrap();
    assert!(report.status.success());
    String::from_utf8(report.stdout).unwrap().lines().map(str::trim).find(|l| l.starts_with("helper launch:")).unwrap().to_owned()
}

#[test]
fn guarded_helpers_start_and_recorder_receives_requested_stream() {
    // Only the child gets an inheritable dummy descriptor; unrelated test
    // processes never see one. A high number avoids shell/stdio bookkeeping.
    let dummy = rustix::io::fcntl_dupfd_cloexec(File::open("/dev/null").unwrap(), 64).unwrap();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &format!("test ! -e /proc/self/fd/{}", dummy.as_raw_fd())]);
    // SAFETY: fcntl is async-signal-safe; the closure owns the descriptor.
    unsafe { cmd.pre_exec(move || Ok(rustix::io::fcntl_setfd(&dummy, rustix::io::FdFlags::empty())?)) };
    assert!(util::inherit_nothing(&mut cmd).status().unwrap().success());
    assert!(util::spawn_detached(&[OsStr::new("/bin/true")], &[]));

    let (stream, writer) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    File::from(writer).write_all(b"test stream").unwrap();
    let args = ["/bin/cat".into(), "/proc/self/fd/3".into()];
    let output = record::spawn(&args, Some(&stream), Stdio::piped(), Stdio::null()).unwrap().wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"test stream");
    assert!(diagnose_helper_launch().contains("ok (descriptor isolation enabled)"));
}

// A local fault fixture, not a production sandbox. Change the result of
// just close_range on this disposable thread and its future children.
fn deny_close_range(errno: i32) {
    fn instruction(code: u32, skip_if_false: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code: code as u16, jt: 0, jf: skip_if_false, k }
    }
    let mut filter = [
        instruction(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, std::mem::offset_of!(libc::seccomp_data, nr) as u32),
        instruction(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 1, libc::SYS_close_range as u32),
        instruction(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
        instruction(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
    rustix::thread::set_no_new_privs(true).unwrap();
    // SAFETY: the kernel copies this valid program while the array is alive.
    let ret = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program, 0usize, 0usize) };
    assert_eq!(ret, 0, "installing test filter: {}", io::Error::last_os_error());
}

#[test]
fn no_helper_starts_if_descriptor_isolation_is_unavailable() {
    // Missing syscall, unsupported CLOEXEC flag, or denied by policy.
    for errno in [libc::ENOSYS, libc::EINVAL, libc::EPERM] {
        std::thread::spawn(move || {
            deny_close_range(errno);
            let ordinary = util::command("/bin/true").unwrap().spawn().unwrap_err();
            assert_eq!(ordinary.raw_os_error(), Some(errno));
            assert!(!util::spawn_detached(&[OsStr::new("/bin/true")], &[]));
            let recorder = record::spawn(&["/bin/true".into()], None, Stdio::null(), Stdio::null()).unwrap_err();
            assert_eq!(recorder.raw_os_error(), Some(errno));
            let probe = diagnose_helper_launch();
            assert!(probe.contains(&io::Error::from_raw_os_error(errno).to_string()), "{probe}");
            assert!(probe.contains("close_range(CLOSE_RANGE_CLOEXEC)"), "{probe}");
        })
        .join()
        .unwrap();
    }
}
