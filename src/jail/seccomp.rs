//! The system call filter every command in the jail runs under.
//!
//! The namespaces carry the isolation. This filter removes kernel attack surface that a
//! development tool has no use for: nested namespaces, mounting, kernel modules, keyrings, bpf,
//! and typing into the controlling terminal.
//!
//! It is a deny list. An allow list would have to anticipate every call that compilers, package
//! managers and language runtimes make, and would break on the first one it missed.
//!
//! The program is classic BPF, assembled here by hand. It runs once per system call:
//!
//! ```text
//! wrong architecture         -> kill the process
//! x32 call (x86_64 only)     -> ENOSYS
//! a call in REFUSED          -> its errno
//! clone, unshare             -> EPERM when they ask for a new user namespace
//! ioctl                      -> EPERM for TIOCSTI and TIOCLINUX
//! anything else              -> allowed
//! ```

use crate::sys::{SockFilter, ENOSYS, EPERM};

// Classic BPF opcodes.
const LOAD_WORD: u16 = 0x20; // A = the 32-bit word at offset k of the call's description
const JUMP_IF_EQUAL: u16 = 0x15;
const JUMP_IF_ANY_BIT: u16 = 0x45;
const JUMP_IF_AT_LEAST: u16 = 0x35;
const RETURN: u16 = 0x06;

// What a filter may answer.
const ALLOW: u32 = 0x7fff_0000;
const KILL_PROCESS: u32 = 0x8000_0000;
const fn errno(code: i32) -> u32 {
    0x0005_0000 | code as u32
}

// Offsets into `struct seccomp_data`. Both supported architectures are little endian, so the
// low word of a 64-bit argument comes first.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;
const ARG1_LOW: u32 = 24;

#[cfg(target_arch = "x86_64")]
const THIS_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const THIS_ARCH: u32 = 0xC000_00B7;

/// Calls made through the x32 ABI carry this bit. They reach the same kernel code under
/// different numbers, so a filter keyed on numbers has to reject them.
const X32_BIT: u32 = 0x4000_0000;

const CLONE_NEWUSER: u32 = 0x1000_0000;
/// Puts a byte into the terminal's input, as if it had been typed.
pub const TIOCSTI: u32 = 0x5412;
/// The Linux console's own requests. One of them pastes the screen selection into the input.
pub const TIOCLINUX: u32 = 0x541C;

/// A system call with its number on each architecture and the error it gets in the jail.
pub struct Denied {
    pub name: &'static str,
    x86_64: u32,
    aarch64: u32,
    pub errno: i32,
}

/// Calls that are refused for one reason.
pub struct Group {
    /// What the calls do, to follow the words "the jail refuses".
    pub what: &'static str,
    pub calls: &'static [Denied],
}

const fn deny(name: &'static str, x86_64: u32, aarch64: u32, errno: i32) -> Denied {
    Denied {
        name,
        x86_64,
        aarch64,
        errno,
    }
}

/// Every call the jail refuses outright. This table is the single list: the filter is
/// assembled from it, and `pirca selftest` makes each call in it from inside a jail.
pub const REFUSED: &[Group] = &[
    // The jail's view is final.
    Group {
        what: "changing the mount table",
        calls: &[
            deny("mount", 165, 40, EPERM),
            deny("umount2", 166, 39, EPERM),
            deny("pivot_root", 155, 41, EPERM),
            deny("open_tree", 428, 428, EPERM),
            deny("move_mount", 429, 429, EPERM),
            deny("fsopen", 430, 430, EPERM),
            deny("fsconfig", 431, 431, EPERM),
            deny("fsmount", 432, 432, EPERM),
            deny("fspick", 433, 433, EPERM),
            deny("mount_setattr", 442, 442, EPERM),
        ],
    },
    Group {
        what: "joining another namespace",
        calls: &[deny("setns", 308, 268, EPERM)],
    },
    Group {
        what: "loading code into the kernel",
        calls: &[
            deny("init_module", 175, 105, EPERM),
            deny("finit_module", 313, 273, EPERM),
            deny("delete_module", 176, 106, EPERM),
            deny("kexec_load", 246, 104, EPERM),
            deny("kexec_file_load", 320, 294, EPERM),
            deny("bpf", 321, 280, EPERM),
        ],
    },
    Group {
        what: "interfaces with a history of escalation",
        calls: &[
            deny("perf_event_open", 298, 241, EPERM),
            deny("userfaultfd", 323, 282, EPERM),
            deny("open_by_handle_at", 304, 265, EPERM),
        ],
    },
    // The kernel keyring is not fully separated by namespaces.
    Group {
        what: "the kernel keyring",
        calls: &[
            deny("add_key", 248, 217, EPERM),
            deny("request_key", 249, 218, EPERM),
            deny("keyctl", 250, 219, EPERM),
        ],
    },
    Group {
        what: "the state of the whole machine",
        calls: &[
            deny("swapon", 167, 224, EPERM),
            deny("swapoff", 168, 225, EPERM),
            deny("reboot", 169, 142, EPERM),
            deny("acct", 163, 89, EPERM),
            deny("quotactl", 179, 60, EPERM),
            deny("settimeofday", 164, 170, EPERM),
            deny("clock_settime", 227, 112, EPERM),
            deny("adjtimex", 159, 171, EPERM),
            deny("clock_adjtime", 305, 266, EPERM),
        ],
    },
    // Where the machine does not restrict it, anyone may read the kernel's log, and it names
    // processes and devices that are not in the jail.
    Group {
        what: "the kernel's log",
        calls: &[deny("syslog", 103, 116, EPERM)],
    },
    // These answer as if they did not exist. clone3 takes its flags through a pointer, which
    // a filter cannot read. Answering "no such call" makes libc fall back to clone, whose
    // flags are inspected below. io_uring performs I/O that never passes through this filter.
    // Runtimes that use it fall back to ordinary calls when it is missing.
    Group {
        what: "calls a filter cannot see into",
        calls: &[
            deny("clone3", 435, 435, ENOSYS),
            deny("io_uring_setup", 425, 425, ENOSYS),
            deny("io_uring_enter", 426, 426, ENOSYS),
            deny("io_uring_register", 427, 427, ENOSYS),
        ],
    },
];

fn denied() -> impl Iterator<Item = &'static Denied> {
    REFUSED.iter().flat_map(|group| group.calls)
}

#[cfg(target_arch = "x86_64")]
const CLONE: u32 = 56;
#[cfg(target_arch = "aarch64")]
const CLONE: u32 = 220;
#[cfg(target_arch = "x86_64")]
const UNSHARE: u32 = 272;
#[cfg(target_arch = "aarch64")]
const UNSHARE: u32 = 97;
#[cfg(target_arch = "x86_64")]
const IOCTL: u32 = 16;
#[cfg(target_arch = "aarch64")]
const IOCTL: u32 = 29;

impl Denied {
    pub fn number(&self) -> u32 {
        if cfg!(target_arch = "x86_64") {
            self.x86_64
        } else {
            self.aarch64
        }
    }
}

fn op(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// Assembles the filter for the architecture pirca was built for.
pub fn filter() -> Vec<SockFilter> {
    let mut program = vec![
        op(LOAD_WORD, 0, 0, ARCH),
        op(JUMP_IF_EQUAL, 1, 0, THIS_ARCH),
        op(RETURN, 0, 0, KILL_PROCESS),
        op(LOAD_WORD, 0, 0, NR),
    ];
    if cfg!(target_arch = "x86_64") {
        program.push(op(JUMP_IF_AT_LEAST, 0, 1, X32_BIT));
        program.push(op(RETURN, 0, 0, errno(ENOSYS)));
    }
    for call in denied() {
        program.push(op(JUMP_IF_EQUAL, 0, 1, call.number()));
        program.push(op(RETURN, 0, 0, errno(call.errno)));
    }
    // Each block below ends by loading the call number again, because it replaced it with an
    // argument, and the comparisons after it need the number.
    for call in [CLONE, UNSHARE] {
        program.push(op(JUMP_IF_EQUAL, 0, 4, call));
        program.push(op(LOAD_WORD, 0, 0, ARG0_LOW));
        program.push(op(JUMP_IF_ANY_BIT, 0, 1, CLONE_NEWUSER));
        program.push(op(RETURN, 0, 0, errno(EPERM)));
        program.push(op(LOAD_WORD, 0, 0, NR));
    }
    // The kernel reads an ioctl request as 32 bits, so comparing the low word is exact.
    program.push(op(JUMP_IF_EQUAL, 0, 5, IOCTL));
    program.push(op(LOAD_WORD, 0, 0, ARG1_LOW));
    program.push(op(JUMP_IF_EQUAL, 1, 0, TIOCSTI));
    program.push(op(JUMP_IF_EQUAL, 0, 1, TIOCLINUX));
    program.push(op(RETURN, 0, 0, errno(EPERM)));
    program.push(op(LOAD_WORD, 0, 0, NR));

    program.push(op(RETURN, 0, 0, ALLOW));
    program
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the kernel hands a filter for one system call.
    struct Call {
        nr: u32,
        arch: u32,
        args: [u64; 6],
    }

    impl Call {
        fn new(nr: u32, args: &[u64]) -> Call {
            let mut all = [0u64; 6];
            all[..args.len()].copy_from_slice(args);
            Call {
                nr,
                arch: THIS_ARCH,
                args: all,
            }
        }

        fn word(&self, offset: u32) -> u32 {
            match offset {
                NR => self.nr,
                ARCH => self.arch,
                16.. => {
                    let arg = self.args[((offset - 16) / 8) as usize];
                    if offset.is_multiple_of(8) {
                        arg as u32
                    } else {
                        (arg >> 32) as u32
                    }
                }
                _ => panic!("the filter read offset {offset}"),
            }
        }
    }

    /// Interprets the subset of classic BPF the filter uses, the way the kernel would.
    fn answer(program: &[SockFilter], call: &Call) -> u32 {
        let mut accumulator = 0u32;
        let mut pc = 0usize;
        loop {
            let instruction = program.get(pc).expect("a jump left the program");
            pc += 1;
            let taken = match instruction.code {
                LOAD_WORD => {
                    accumulator = call.word(instruction.k);
                    continue;
                }
                RETURN => return instruction.k,
                JUMP_IF_EQUAL => accumulator == instruction.k,
                JUMP_IF_ANY_BIT => accumulator & instruction.k != 0,
                JUMP_IF_AT_LEAST => accumulator >= instruction.k,
                other => panic!("the filter used opcode {other:#x}"),
            };
            pc += if taken {
                instruction.jt
            } else {
                instruction.jf
            } as usize;
        }
    }

    fn verdict(call: Call) -> u32 {
        answer(&filter(), &call)
    }

    #[test]
    fn ordinary_calls_are_allowed() {
        // Each with its number on x86-64 and on aarch64. One number means two different
        // calls there: 60 is `exit` on the first and `quotactl` on the second.
        const ORDINARY: &[(&str, u32, u32)] = &[
            ("read", 0, 63),
            ("write", 1, 64),
            ("close", 3, 57),
            ("mmap", 9, 222),
            ("execve", 59, 221),
            ("exit", 60, 93),
            ("exit_group", 231, 94),
            ("openat", 257, 56),
            ("newfstatat", 262, 79),
        ];
        for (name, x86_64, aarch64) in ORDINARY {
            let number = if cfg!(target_arch = "x86_64") {
                *x86_64
            } else {
                *aarch64
            };
            assert_eq!(verdict(Call::new(number, &[])), ALLOW, "{name}");
        }
    }

    #[test]
    fn every_denied_call_gets_its_errno() {
        for call in denied() {
            assert_eq!(
                verdict(Call::new(call.number(), &[])),
                errno(call.errno),
                "{}",
                call.name
            );
        }
    }

    #[test]
    fn a_new_user_namespace_is_refused_and_a_plain_fork_is_not() {
        const SIGCHLD: u64 = 17;
        const CLONE_NEWNS: u64 = 0x0002_0000;
        for call in [CLONE, UNSHARE] {
            assert_eq!(
                verdict(Call::new(call, &[CLONE_NEWUSER as u64])),
                errno(EPERM)
            );
            assert_eq!(
                verdict(Call::new(
                    call,
                    &[CLONE_NEWUSER as u64 | CLONE_NEWNS | SIGCHLD]
                )),
                errno(EPERM)
            );
            assert_eq!(verdict(Call::new(call, &[SIGCHLD])), ALLOW);
            assert_eq!(
                verdict(Call::new(call, &[CLONE_NEWNS])),
                ALLOW,
                "the kernel refuses this one itself, for lack of capabilities"
            );
        }
    }

    #[test]
    fn typing_into_the_terminal_is_refused_even_with_high_bits_set() {
        assert_eq!(
            verdict(Call::new(IOCTL, &[0, TIOCSTI as u64])),
            errno(EPERM)
        );
        assert_eq!(
            verdict(Call::new(IOCTL, &[0, TIOCLINUX as u64])),
            errno(EPERM)
        );
        assert_eq!(
            verdict(Call::new(
                IOCTL,
                &[0, 0xdead_0000_0000_0000 | TIOCSTI as u64]
            )),
            errno(EPERM)
        );
        const TIOCGWINSZ: u64 = 0x5413;
        assert_eq!(verdict(Call::new(IOCTL, &[0, TIOCGWINSZ])), ALLOW);
    }

    #[test]
    fn calls_after_an_argument_check_still_see_the_call_number() {
        // The clone and ioctl blocks overwrite the accumulator. A call that falls through them
        // must still be compared by number, and one that matches nothing must be allowed.
        let highest = denied().map(Denied::number).max().unwrap();
        assert_eq!(
            verdict(Call::new(
                highest + 1,
                &[CLONE_NEWUSER as u64, TIOCSTI as u64]
            )),
            ALLOW
        );
        assert_eq!(verdict(Call::new(IOCTL, &[CLONE_NEWUSER as u64, 0])), ALLOW);
    }

    #[test]
    fn a_foreign_architecture_is_killed() {
        let mut call = Call::new(1, &[]);
        call.arch = 0x4000_0003; // 32-bit x86
        assert_eq!(verdict(call), KILL_PROCESS);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x32_calls_do_not_exist() {
        assert_eq!(verdict(Call::new(X32_BIT | 165, &[])), errno(ENOSYS));
    }

    #[test]
    fn every_jump_lands_inside_the_program_and_the_program_fits() {
        let program = filter();
        for (index, instruction) in program.iter().enumerate() {
            if matches!(
                instruction.code,
                JUMP_IF_EQUAL | JUMP_IF_ANY_BIT | JUMP_IF_AT_LEAST
            ) {
                assert!(index + 1 + (instruction.jt as usize) < program.len());
                assert!(index + 1 + (instruction.jf as usize) < program.len());
            }
        }
        assert_eq!(program.last().unwrap().code, RETURN);
        assert!(
            program.len() <= 4096,
            "the kernel accepts at most 4096 instructions"
        );
    }

    #[test]
    fn no_call_is_listed_twice() {
        let mut numbers: Vec<u32> = denied()
            .map(Denied::number)
            .chain([CLONE, UNSHARE, IOCTL])
            .collect();
        numbers.sort_unstable();
        let before = numbers.len();
        numbers.dedup();
        assert_eq!(numbers.len(), before);
    }
}
