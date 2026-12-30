//! Installing without waiting for the disk.
//!
//! Package managers have the disk confirm what they write, several times for each
//! package, so that a power cut leaves a system that still starts. A system that
//! isn't finished doesn't start either way, and is begun again. There the waiting
//! is for nothing, and with dpkg it's half of the whole install.
//!
//! What's started in here is told at once that everything is on the disk, by a
//! filter in the kernel: it's what `systemd-nspawn --suppress-sync` does. Unlike
//! each package manager's own setting it covers what packages run, too. Whoever
//! uses this has everything written with one real `sync` at the end
//! ([`crate::exec::Ctx::write_out`]).
//!
//! Only Linux has that. Elsewhere there's nothing to install, and commands stay as
//! they are.

use std::io;
use std::process::Command;

#[cfg(not(target_os = "linux"))]
pub fn unsynced(command: &mut Command) -> &mut Command {
    command
}

#[cfg(not(target_os = "linux"))]
pub fn run(_line: &str) -> io::Error {
    io::ErrorKind::Unsupported.into()
}

#[cfg(target_os = "linux")]
pub use linux::{run, unsynced};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// What `seccomp_data` starts with: the call's number, and whose numbers it goes by.
    const CALL: u32 = 0;
    const KIND: u32 = 4;
    const X86_64: u32 = 0xc000_003e;

    const CALLS: [i64; 6] =
        [libc::SYS_fsync, libc::SYS_fdatasync, libc::SYS_sync_file_range, libc::SYS_msync, libc::SYS_sync, libc::SYS_syncfs];

    const fn step(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code: code as u16, jt, jf, k }
    }

    /// Any of [`CALLS`] succeeds without being made, and every other call is made.
    const FILTER: [libc::sock_filter; CALLS.len() + 5] = {
        const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
        const SAME: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        const ANSWER: u32 = libc::BPF_RET | libc::BPF_K;
        const N: usize = CALLS.len();
        let mut out = [step(ANSWER, 0, 0, libc::SECCOMP_RET_ALLOW); N + 5];
        out[0] = step(LOAD, 0, 0, KIND);
        out[1] = step(SAME, 0, N as u8 + 1, X86_64);
        out[2] = step(LOAD, 0, 0, CALL);
        let mut i = 0;
        while i < N {
            out[3 + i] = step(SAME, (N - i) as u8, 0, CALLS[i] as u32);
            i += 1;
        }
        // out[N + 3] lets the call through. An error of 0 is success.
        out[N + 4] = step(ANSWER, 0, 0, libc::SECCOMP_RET_ERRNO);
        out
    };

    /// Put `command`, and all it starts, behind the filter. That takes root. If the
    /// kernel refuses, it runs as it would have, only slower.
    pub fn unsynced(command: &mut Command) -> &mut Command {
        // Between fork and exec: one system call, and nothing that allocates.
        unsafe {
            command.pre_exec(|| {
                let program = libc::sock_fprog { len: FILTER.len() as u16, filter: FILTER.as_ptr() as *mut _ };
                libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program as *const libc::sock_fprog);
                Ok(())
            })
        }
    }

    /// `manifest __unsynced LINE`: become that shell, behind the filter. For root's
    /// commands of someone who isn't root, on whose own process the filter can't be put
    /// without `sudo` ending there.
    pub fn run(line: &str) -> io::Error {
        unsynced(Command::new("sh").arg("-c").arg(line)).exec()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// What the kernel would do with the filter.
        fn answer(kind: u32, call: u32) -> u32 {
            let (mut at, mut value) = (0, 0);
            loop {
                let s = FILTER[at];
                at += 1;
                match s.code as u32 {
                    c if c == libc::BPF_LD | libc::BPF_W | libc::BPF_ABS => value = if s.k == KIND { kind } else { call },
                    c if c == libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K => at += if value == s.k { s.jt } else { s.jf } as usize,
                    _ => return s.k,
                }
            }
        }

        #[test]
        fn only_waiting_for_the_disk_is_left_out() {
            for call in CALLS {
                assert_eq!(answer(X86_64, call as u32), libc::SECCOMP_RET_ERRNO, "{call}");
            }
            for call in [libc::SYS_write, libc::SYS_rename, libc::SYS_execve, libc::SYS_mount, 0, 9999] {
                assert_eq!(answer(X86_64, call as u32), libc::SECCOMP_RET_ALLOW, "{call}");
            }
            // Another architecture's numbers mean other calls.
            assert_eq!(answer(0x4000_0003, libc::SYS_fsync as u32), libc::SECCOMP_RET_ALLOW);
        }

        #[test]
        fn the_command_runs_whether_or_not_the_filter_is_allowed() {
            let out = unsynced(Command::new("sh").args(["-c", "echo here; exit 3"])).output().unwrap();
            assert_eq!((out.status.code(), &out.stdout[..]), (Some(3), &b"here\n"[..]));
        }
    }
}
