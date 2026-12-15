#[cfg(unix)]
use std::sync::OnceLock;

#[cfg(unix)]
static ABORT_LINE: OnceLock<String> = OnceLock::new();

#[cfg(unix)]
extern "C" fn log_abort(signal: libc::c_int) {
    // Published before sigaction. get() never blocks, and the bytes remain
    // valid for the life of the process. Keep this path async-signal-safe.
    if let Some(line) = ABORT_LINE.get() {
        unsafe {
            libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
        }
    }
    // SA_RESETHAND already restored the default action. Re-raise so even an
    // externally delivered SIGABRT still terminates the process by signal.
    unsafe {
        libc::raise(signal);
    }
}

#[cfg(unix)]
pub(super) fn install() -> std::io::Result<()> {
    ABORT_LINE.get_or_init(|| format!("lark fatal pid={} signal=SIGABRT\n", std::process::id()));
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = log_abort as *const () as libc::sighandler_t;
    // Rust provides an alternate signal stack on its own worker threads.
    // Use it when available, including when Rust aborts on stack overflow.
    action.sa_flags = libc::SA_ONSTACK | libc::SA_RESETHAND;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGABRT, &action, std::ptr::null_mut()) == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        os::unix::process::ExitStatusExt,
        process::{Command, Stdio},
    };

    const MODE: &str = "FAE_TEST_LARK_CRASH_MODE";

    #[test]
    fn crash_child() {
        let Some(mode) = std::env::var_os(MODE) else {
            return;
        };
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) }, 0);
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
        install().unwrap();
        match mode.to_str() {
            Some("abort") => std::process::abort(),
            #[cfg(target_os = "linux")]
            Some("stack") => {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_stack_size(128 * 1024)
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    tokio::spawn(async {
                        crate::lark::thread::TopicCreateAttempt::new("synthetic", 1)
                            .log(format_args!("reply_request_start"));
                        exhaust_stack(0);
                    })
                    .await
                    .unwrap();
                });
            }
            _ => panic!("unknown crash test mode"),
        }
    }

    #[cfg(target_os = "linux")]
    #[inline(never)]
    fn exhaust_stack(depth: usize) {
        use std::hint::black_box;

        // Use small steps so the overflow lands on the guard page.
        let mut frame = [0u8; 512];
        black_box(&mut frame);
        if black_box(depth) < 1024 {
            exhaust_stack(depth + 1);
        }
        black_box(&frame);
    }

    fn crash_output(mode: &str) -> String {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lark::crash::tests::crash_child", "--nocapture"])
            .env(MODE, mode)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.signal(), Some(libc::SIGABRT), "{stderr}");
        let marker = format!("lark fatal pid={pid} signal=SIGABRT");
        assert_eq!(
            stderr.lines().filter(|line| *line == marker).count(),
            1,
            "{stderr}"
        );
        stderr
    }

    #[test]
    fn abort_logs_before_terminating_by_signal() {
        crash_output("abort");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tokio_stack_overflow_preserves_rust_diagnostics_and_adds_marker() {
        let stderr = crash_output("stack");
        let stage = stderr.find("lark topic_create").expect(&stderr);
        let overflow = stderr.find("stack overflow, aborting").expect(&stderr);
        let marker = stderr.find("lark fatal").expect(&stderr);
        assert!(stage < overflow && overflow < marker, "{stderr}");
        let stage_line = stderr[stage..].lines().next().unwrap();
        assert!(
            stage_line.ends_with("phase=reply_request_start"),
            "{stderr}"
        );
        let tid = stage_line
            .split_whitespace()
            .find_map(|field| field.strip_prefix("tid="))
            .expect(&stderr);
        assert!(
            stderr.contains(&format!("({tid}) has overflowed its stack")),
            "{stderr}"
        );
    }
}
