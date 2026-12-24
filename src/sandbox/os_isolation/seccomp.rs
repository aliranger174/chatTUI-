//! Bubblewrap provides filesystem and PID isolation. These additional syscall
//! denials still matter inside a namespace, especially for visible Unix sockets
//! and for listeners when the command shares the host network.

use std::io::{self, Write};

// Linux audit architecture, seccomp_data offsets and classic BPF encoding.
#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;
#[cfg(target_arch = "arm")]
const ARCH: u32 = 0x4000_0028;
const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const HAS_BITS: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;

/// Send a short array of native sock_filter records to bwrap --seccomp.
/// Use libc's target syscall constants rather than a private syscall table.
pub(super) fn filter(network: bool) -> io::Result<io::PipeReader> {
    if cfg!(target_endian = "big") || cfg!(all(target_arch = "x86_64", target_pointer_width = "32"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported Linux seccomp ABI",
        ));
    }
    let mut bytes = Vec::new();
    let mut emit = |code: u16, jt: u8, jf: u8, k: u32| {
        bytes.extend(code.to_ne_bytes());
        bytes.extend([jt, jf]);
        bytes.extend(k.to_ne_bytes());
    };
    emit(LOAD, 0, 0, 4); // arch
    emit(EQUAL, 1, 0, ARCH);
    emit(RETURN, 0, 0, DENY);
    emit(LOAD, 0, 0, 0); // nr
    #[cfg(target_arch = "x86_64")]
    {
        // The x32 ABI shares AUDIT_ARCH_X86_64 but uses different syscall numbers.
        emit(HAS_BITS, 0, 1, 0x4000_0000);
        emit(RETURN, 0, 0, DENY);
    }
    let always = [
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_reboot,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_keyctl,
        libc::SYS_perf_event_open,
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ];
    let offline = [
        libc::SYS_connect,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_recvmmsg,
        libc::SYS_sendmmsg,
        libc::SYS_shutdown,
    ];
    for syscall in always
        .into_iter()
        .chain(offline.into_iter().filter(|_| !network))
    {
        emit(EQUAL, 0, 1, syscall as u32);
        emit(RETURN, 0, 0, DENY);
    }
    // clone3 passes a pointer. libc can fall back to clone with visible flags.
    emit(EQUAL, 0, 1, libc::SYS_clone3 as u32);
    emit(RETURN, 0, 0, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32);
    let namespaces = libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWCGROUP;
    for (syscall, op, value) in [
        (libc::SYS_clone, HAS_BITS, namespaces as u32),
        (libc::SYS_kill, EQUAL, u32::MAX), // kill(-1, signal)
    ] {
        emit(EQUAL, 0, 4, syscall as u32);
        emit(LOAD, 0, 0, 16); // args[0] low word
        emit(op, 0, 1, value);
        emit(RETURN, 0, 0, DENY);
        emit(RETURN, 0, 0, ALLOW);
    }
    emit(EQUAL, 1, 0, libc::SYS_socket as u32);
    emit(RETURN, 0, 0, ALLOW);
    emit(LOAD, 0, 0, 16);
    for family in [
        libc::AF_UNIX,
        libc::AF_NETLINK,
        libc::AF_INET,
        libc::AF_INET6,
    ]
    .into_iter()
    .take(if network { 4 } else { 2 })
    {
        emit(EQUAL, 0, 1, family as u32);
        emit(RETURN, 0, 0, ALLOW);
    }
    emit(RETURN, 0, 0, DENY);
    // Well below one Linux pipe buffer. No writer thread or shared temporary file.
    assert!(bytes.len() <= libc::PIPE_BUF);
    let (reader, mut writer) = io::pipe()?;
    writer.write_all(&bytes)?;
    Ok(reader)
}
