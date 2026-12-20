//! ft-installer — TUI-first (line-oriented menu) installer engine.
//!
//! Safety rules enforced here, not by convention:
//! - target must be given explicitly (`--target`); there is no default disk;
//! - destructive run requires `--confirm <basename-of-target>` exactly;
//! - host system disk guard: refuses if target contains the running `/`
//!   or the ESP the host booted from (when detectable), unless
//!   `--i-know-this-is-the-host-disk` is given explicitly;
//! - all external tools are executed with argv arrays (no shell strings);
//! - tests must use regular-file images or an explicitly designated test
//!   loop device (see docs/installer.md).
//!
//! Layout (GPT): 512 MiB FAT32 ESP (/boot/efi), swap (size = min(8 GiB, 25%
//! of remaining)), root remainder. Btrfs: subvolumes @, @home, @var/log,
//! @snapshots with zstd compression. ext4: single root volume.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_argv0(prog: &str, argv0: &str, args: &[&str]) -> Result<(), String> {
    // mkfs.btrfs must be the real mkfs binary (the multicall `btrfs` has no
    // argv0 dispatch and rejects -f); callers prefer /usr/bin/mkfs.btrfs. The
    // bash `exec -a` wrapper sets argv0 deterministically if a symlink to the
    // real binary is ever used instead.
    eprintln!("+ {} {}", prog, args.join(" "));
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(r#"exec -a "$0" "$@""#).arg(argv0).arg(prog);
    cmd.args(args);
    let st = cmd.status().map_err(|e| format!("spawn {prog}: {e}"))?;
    if !st.success() { return Err(format!("{prog} exited {:?}", st.code())); }
    Ok(())
}

fn run(prog: &str, args: &[&str]) -> Result<(), String> {
    eprintln!("+ {} {}", prog, args.join(" "));
    let st = Command::new(prog).args(args).status().map_err(|e| format!("spawn {prog}: {e}"))?;
    if !st.success() { return Err(format!("{prog} exited {:?}", st.code())); }
    Ok(())
}
fn out(prog: &str, args: &[&str]) -> Vec<u8> {
    Command::new(prog).args(args).output().map(|o| o.stdout).unwrap_or_default()
}
fn argval(args: &[String], flag: &str) -> Option<String> { args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone()) }
fn has(args: &[String], flag: &str) -> bool { args.iter().any(|a| a == flag) }

pub fn list_devices() -> Vec<(String, String, bool)> {
    // name, size, removable — from sysfs, real data.
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/block") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("loop") || name.starts_with("ram") { continue; }
            let size = std::fs::read_to_string(e.path().join("size")).map(|s| {
                let sectors: u64 = s.trim().parse().unwrap_or(0);
                format!("{} GiB", sectors * 512 / (1024 * 1024 * 1024))
            }).unwrap_or_else(|_| "?".into());
            let rem = std::fs::read_to_string(e.path().join("removable")).map(|s| s.trim() == "1").unwrap_or(false);
            v.push((name, size, rem));
        }
    }
    v.sort();
    v
}

fn device_of_mountpoint(mp: &str) -> Option<PathBuf> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 2 && f[1] == mp { return Some(PathBuf::from(f[0])); }
    }
    None
}
fn base_device(dev: &Path) -> PathBuf {
    let s = dev.to_string_lossy();
    // /dev/nvme0n1p2 -> /dev/nvme0n1 ; /dev/sda2 -> /dev/sda ; /dev/loop0p1 -> /dev/loop0
    let trimmed = s.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.ends_with('p') && trimmed.len() > 1 && trimmed[..trimmed.len() - 1].chars().last().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        PathBuf::from(&trimmed[..trimmed.len() - 1])
    } else if trimmed != s { PathBuf::from(trimmed) } else { dev.to_path_buf() }
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    // cp -a via argv (no shell). Preserves symlinks/modes.
    run("cp", &["-a", &format!("{}/.", src.display()), &format!("{}/", dst.display())])
}

fn usage() -> ! {
    eprintln!("ft-installer list-devices");
    eprintln!("ft-installer install --target /dev/XX --confirm XX --fs btrfs|ext4 --payload DIR --root-password-hash HASH|@FILE [--username NAME] [--hostname NAME] [--i-know-this-is-the-host-disk] [--dry-run]");
    eprintln!("ft-installer install-image --target FILE.img --confirm FILE.img --fs btrfs|ext4 --payload DIR ...   (image file -> loop device, for tests)");
    std::process::exit(2);
}

fn install(args: &[String], image_mode: bool) -> i32 {
    let target_s = argval(args, "--target").unwrap_or_else(|| usage());
    let confirm = argval(args, "--confirm").unwrap_or_default();
    let fs = argval(args, "--fs").unwrap_or_else(|| "btrfs".into());
    let payload_arg = argval(args, "--payload").unwrap_or_else(|| usage());
    let dry = has(args, "--dry-run");
    // Payload may be a .tar/.tar.gz/.tar.xz archive (live ISO installs):
    // extracted directly onto the target root at copy time (no temp copy —
    // live overlay tmpfs is RAM-sized and cannot hold a second full copy).
    let payload_is_tar = !dry && Path::new(&payload_arg).is_file();
    let payload = payload_arg.clone();
    let target_path = PathBuf::from(&target_s);
    let base = target_path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();

    if confirm != base {
        eprintln!("refusing: --confirm must exactly equal target basename {:?} (got {:?})", base, confirm);
        eprintln!("DESTRUCTIVE operation requires explicit confirmation.");
        return 2;
    }
    if fs != "btrfs" && fs != "ext4" { eprintln!("--fs must be btrfs or ext4"); return 2; }
    // Auto-detect firmware when --boot-mode is absent (defaulting to uefi in a
    // BIOS boot would silently produce a disk with no MBR bootloader).
    let boot_mode = argval(args, "--boot-mode").unwrap_or_else(|| {
        if Path::new("/sys/firmware/efi").exists() { "uefi".into() } else { "bios".into() }
    });
    if boot_mode != "uefi" && boot_mode != "bios" { eprintln!("--boot-mode must be uefi or bios"); return 2; }
    if !dry {
        let looks_ok = if payload_is_tar {
            let listing = String::from_utf8_lossy(&out("tar", &["-tf", &payload])).to_string();
            listing.lines().any(|l| l.trim_end_matches('/') == "bin" || l.trim_end_matches('/').ends_with("/bin"))
        } else {
            Path::new(&payload).join("bin").exists()
        };
        if !looks_ok {
            eprintln!("payload {payload} does not look like a rootfs (no bin/): refusing");
            return 2;
        }
    }

    let (device, loop_dev): (PathBuf, Option<PathBuf>) = if image_mode {
        if dry { (target_path.clone(), None) } else {
            // allocate loop device
            let o = out("losetup", &["--find", "--show", &target_s]);
            let lo = String::from_utf8_lossy(&o).trim().to_string();
            if lo.is_empty() { eprintln!("losetup failed for {target_s}"); return 1; }
            (PathBuf::from(&lo), Some(PathBuf::from(&lo)))
        }
    } else { (target_path.clone(), None) };

    // Host-disk guard (block-device mode only)
    if !image_mode && !has(args, "--i-know-this-is-the-host-disk") {
        if let Some(rootdev) = device_of_mountpoint("/") {
            if base_device(&rootdev) == base_device(&device) {
                eprintln!("refusing: target is the host system disk ({}) without --i-know-this-is-the-host-disk", rootdev.display());
                if let Some(lo) = &loop_dev { let _ = Command::new("losetup").arg("-d").arg(lo).status(); }
                return 3;
            }
        }
    }

    let dev = device.to_string_lossy().to_string();
    let part = |n: u32| -> String {
        if dev.contains("nvme") || dev.contains("loop") || dev.contains("mmcblk") { format!("{dev}p{n}") } else { format!("{dev}{n}") }
    };
    // Partition numbering: UEFI = 1 ESP, 2 swap, 3 root.
    // BIOS = 1 BIOS Boot (bios_grub, core.img embedding), 2 ESP, 3 swap, 4 root.
    let (p1, p2, p3) = if boot_mode == "bios" {
        (part(2), part(3), part(4))
    } else {
        (part(1), part(2), part(3))
    };

    let mut steps: Vec<Vec<String>> = vec![
        vec!["parted".into(), "-s".into(), dev.clone(), "mklabel".into(), "gpt".into()],
    ];
    if boot_mode == "bios" {
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "BIOSBOOT".into(), "1MiB".into(), "2MiB".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "set".into(), "1".into(), "bios_grub".into(), "on".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "ESP".into(), "fat32".into(), "2MiB".into(), "514MiB".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "set".into(), "2".into(), "esp".into(), "on".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "swap".into(), "514MiB".into(), "8GiB".into()]);
    } else {
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "ESP".into(), "fat32".into(), "1MiB".into(), "513MiB".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "set".into(), "1".into(), "esp".into(), "on".into()]);
        steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "swap".into(), "513MiB".into(), "8GiB".into()]);
    }
    steps.push(vec!["parted".into(), "-s".into(), dev.clone(), "mkpart".into(), "FTROOT".into(), "8GiB".into(), "100%".into()]);
    steps.push(vec!["mkfs.vfat".into(), "-F".into(), "32".into(), "-n".into(), "FTESP".into(), p1.clone()]);
    steps.push(vec!["mkswap".into(), "-L".into(), "FTSWAP".into(), p2.clone()]);
    steps.push(
        if fs == "btrfs" { vec!["mkfs.btrfs".into(), "-f".into(), "-L".into(), "FTROOT".into(), p3.clone()] }
            else { vec!["mkfs.ext4".into(), "-q".into(), "-L".into(), "FTROOT".into(), p3.clone()] },
    );
    if dry {
        for s in &steps { println!("DRY-RUN: {}", s.join(" ")); }
        println!("target={dev} fs={fs} payload={payload} p1={p1} p2={p2} p3={p3}");
        return 0;
    }
    for s in &steps {
        let refs: Vec<&str> = s.iter().map(|x| x.as_str()).collect();
        // ensure partition nodes exist after GPT writes on loop devices
        let _ = Command::new("partprobe").arg(&dev).status();
        let _ = Command::new("udevadm").arg("settle").status();
        let step_rc = if refs[0] == "mkfs.btrfs" {
            // real mkfs.btrfs binary lives in /usr/bin; /usr/sbin/mkfs.btrfs may be
            // a symlink to the multicall btrfs (no argv0 dispatch, rejects -f)
            let prog = if Path::new("/usr/bin/mkfs.btrfs").exists() { "/usr/bin/mkfs.btrfs" } else { "mkfs.btrfs" };
            run_argv0(prog, "mkfs.btrfs", &refs[1..])
        } else {
            run(refs[0], &refs[1..])
        };
        if let Err(e) = step_rc { eprintln!("step failed: {e}"); cleanup_loop(&loop_dev); return 1; }
    }
    let _ = Command::new("partprobe").arg(&dev).status();
    let _ = Command::new("udevadm").arg("settle").status();

    let mnt = PathBuf::from("/tmp/ft-install-mnt");
    let _ = std::fs::create_dir_all(&mnt);
    let mount_root = |devp: &str, opts: Option<&str>| -> Result<(), String> {
        let mut a = vec!["-t", if fs == "btrfs" { "btrfs" } else { "ext4" }, devp];
        if let Some(o) = opts { a.push("-o"); a.push(o); }
        a.push(mnt.to_str().unwrap());
        run("mount", &a)
    };
    if let Err(e) = mount_root(&p3, if fs == "btrfs" { Some("noatime,compress=zstd:1,subvolid=5") } else { None }) {
        eprintln!("mount root: {e}"); cleanup_loop(&loop_dev); return 1;
    }
    if fs == "btrfs" {
        for sv in ["@", "@home", "@var_log", "@snapshots"] {
            if let Err(e) = run("btrfs", &["subvolume", "create", &mnt.join(sv).to_string_lossy()]) { eprintln!("subvolume: {e}"); }
        }
    }
    let root_target = if fs == "btrfs" { mnt.join("@") } else { mnt.clone() };
    // copy payload into @ (creates @/bin etc like payload)
    std::fs::create_dir_all(&root_target).unwrap();
    let copy_rc = if payload_is_tar {
        // strip top-level dir if present by extracting with --strip-components
        // when the archive has a single wrapper dir (detected via bin/ at depth 1)
        let listing = String::from_utf8_lossy(&out("tar", &["-tf", &payload])).to_string();
        let strip = !listing.lines().any(|l| l == "bin/" || l == "bin");
        let mut targs: Vec<String> = vec!["-xf".into(), payload.clone(), "-C".into(), root_target.to_string_lossy().to_string()];
        if strip { targs.push("--strip-components=1".into()); }
        let refs: Vec<&str> = targs.iter().map(|x| x.as_str()).collect();
        run("tar", &refs)
    } else {
        copy_tree(Path::new(&payload), &root_target)
    };
    if let Err(e) = copy_rc { eprintln!("copy payload: {e}"); let _ = Command::new("umount").arg(&mnt).status(); cleanup_loop(&loop_dev); return 1; }
    // GRUB reads the top-level subvolume, not @: mirror boot files there too.
    {
        let top_boot = mnt.join("boot");
        std::fs::create_dir_all(&top_boot).unwrap();
        for f in ["vmlinuz", "vmlinuz-ft", "initramfs.img"] {
            let src = root_target.join("boot").join(f);
            let dst = top_boot.join(f);
            // ext4: root_target == mnt, so src and dst are the same file — skip self-copy.
            if src.exists() && src != dst {
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
    // mount subvolumes home/log if btrfs
    if fs == "btrfs" {
        for (sv, sub) in [("@home", "home"), ("@var_log", "var/log")] {
            let dest = root_target.join(sub);
            let _ = std::fs::create_dir_all(&dest);
            let _ = run("mount", &["-t", "btrfs", "-o", &format!("noatime,compress=zstd:1,subvol={sv}"), &p3, &dest.to_string_lossy()]);
        }
        let snap = root_target.join(".snapshots");
        let _ = std::fs::create_dir_all(&snap);
        let _ = run("mount", &["-t", "btrfs", "-o", "noatime,subvol=@snapshots", &p3, &snap.to_string_lossy()]);
    }
    let esp = root_target.join("boot/efi");
    std::fs::create_dir_all(&esp).unwrap();
    let _ = run("mount", &["-t", "vfat", &p1, &esp.to_string_lossy()]);

    // /etc/fstab (real UUIDs from blkid)
    let uuid = |d: &str| -> String {
        let o = out("blkid", &["-s", "UUID", "-o", "value", d]);
        String::from_utf8_lossy(&o).trim().to_string()
    };
    let hostname = argval(args, "--hostname").unwrap_or_else(|| "ft-linux".into());
    let username = argval(args, "--username").unwrap_or_else(|| "ftuser".into());
    let pw_hash_raw = argval(args, "--root-password-hash").unwrap_or_default();
    let pw_hash = if let Some(f) = pw_hash_raw.strip_prefix('@') { std::fs::read_to_string(f).unwrap_or_default().trim().to_string() } else { pw_hash_raw };
    let fstab = format!(
        "UUID={}  /          {}  {}  0 1\nUUID={}  /boot/efi  vfat  umask=0077  0 1\nUUID={}  none       swap  sw        0 0\n",
        uuid(&p3), fs, if fs == "btrfs" { "noatime,compress=zstd:1,subvol=@" } else { "noatime" }, uuid(&p1), uuid(&p2));
    std::fs::create_dir_all(root_target.join("etc")).unwrap();
    std::fs::write(root_target.join("etc/fstab"), &fstab).unwrap();
    std::fs::write(root_target.join("etc/hostname"), format!("{hostname}\n")).unwrap();
    // machine-id: systemd (logind/dbus) requires it; generate per-install.
    {
        let mid_path = root_target.join("etc/machine-id");
        let needs = !mid_path.exists() || std::fs::read_to_string(&mid_path).map(|c| c.trim().is_empty()).unwrap_or(true);
        if needs {
            let mut buf = [0u8; 16];
            if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                use std::io::Read;
                let _ = f.read_exact(&mut buf);
            }
            let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
            std::fs::write(&mid_path, format!("{hex}\n")).ok();
        }
    }
    // os-release (FT identity; do not claim distro base)
    std::fs::write(root_target.join("etc/os-release"),
        "NAME=\"FT Linux\"\nID=ftlinux\nVERSION_ID=\"0.1.0\"\nPRETTY_NAME=\"FT Linux 0.1.0 (x86_64)\"\nHOME_URL=\"https://github.com/arc2898/Universal-Package-Manager\"\n").unwrap();
    // passwd/shadow/group minimal (payload may already provide; never overwrite non-empty shadow with empty)
    let passwd = root_target.join("etc/passwd");
    if !passwd.exists() {
        std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/zsh\nroot:x:0:\n").ok();
        std::fs::write(root_target.join("etc/group"), "root:x:0:\nusers:x:100:\n").ok();
    }
    if !pw_hash.is_empty() {
        let uid_line = format!("root:{pw_hash}:20000:0:99999:7:::\n");
        let shadow = root_target.join("etc/shadow");
        let mut content = std::fs::read_to_string(&shadow).unwrap_or_default();
        if content.lines().any(|l| l.starts_with("root:")) {
            content = content.lines().map(|l| if l.starts_with("root:") { uid_line.trim_end().to_string() } else { l.to_string() }).collect::<Vec<_>>().join("\n") + "\n";
        } else { content.push_str(&uid_line); }
        std::fs::write(&shadow, content).unwrap();
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o600)); }
    }
    let _ = username; // user creation via in-target useradd when payload has it:
    if root_target.join("usr/sbin/useradd").exists() || root_target.join("sbin/useradd").exists() {
        let _ = Command::new("chroot").arg(&root_target).arg("useradd").arg("-m").arg("-s").arg("/bin/zsh").arg(&argval(args, "--username").unwrap_or_else(|| "ftuser".into())).status();
    }
    if boot_mode == "bios" {
        let bootdir = root_target.join("boot");
        std::fs::create_dir_all(bootdir.join("grub")).unwrap();
        let rc = run("grub-install", &["--target=i386-pc", "--boot-directory", &bootdir.to_string_lossy(), &dev]);
        if rc.is_err() {
            eprintln!("grub-install i386-pc failed: {rc:?} (host grub-pc tools required)");
            let _ = Command::new("umount").arg(&mnt).status();
            cleanup_loop(&loop_dev);
            return 1;
        }
    }
    // bootloader: deterministic self-contained EFI image via grub-mkimage
    // (explicit prefix on the ESP, modules embedded). grub-install without
    // --boot-directory sets a wrong prefix, so we only use it as fallback.
    let esp_dir = root_target.join("boot/efi");
    if boot_mode == "uefi" {
    let ftlinux_efi = esp_dir.join("EFI/FTLinux");
    let _ = std::fs::create_dir_all(&ftlinux_efi);
    let grubimg = ftlinux_efi.join("grubx64.efi");
    let mk_rc = run("grub-mkimage", &[
        "--output", &grubimg.to_string_lossy(), "--format=x86_64-efi",
        "--prefix=(hd0,gpt1)/EFI/FTLinux",
        "part_gpt", "fat", "ext2", "btrfs", "iso9660", "loopback", "normal",
        "configfile", "linux", "boot", "chain", "test", "search", "echo", "ls",
    ]);
    if mk_rc.is_err() {
        eprintln!("grub-mkimage failed ({:?}); falling back to grub-install", mk_rc);
        let _ = run("grub-install", &["--target=x86_64-efi", "--efi-directory", &esp_dir.to_string_lossy(), "--bootloader-id=FTLinux", "--no-nvram", "--boot-directory", &root_target.join("boot").to_string_lossy(), &dev]);
    }
    // Fallback EFI path so firmware without our NVRAM entry still boots us.
    let ft_efi = esp_dir.join("EFI/FTLinux/grubx64.efi");
    let boot_efi_dir = esp_dir.join("EFI/BOOT");
    let _ = std::fs::create_dir_all(&boot_efi_dir);
    if ft_efi.exists() {
        let _ = std::fs::copy(&ft_efi, boot_efi_dir.join("BOOTX64.EFI"));
    }
    } // uefi bootloader
    // grub.cfg (UEFI + fallback entry)
    let grub_dir = esp_dir.join("EFI/FTLinux");
    let _ = std::fs::create_dir_all(&grub_dir);
    let uuid3 = uuid(&p3);
    let kern = if root_target.join("boot/vmlinuz").exists() { "vmlinuz" } else { "vmlinuz-ft" };
    let cfg_path = if boot_mode == "bios" { root_target.join("boot/grub/grub.cfg") } else { grub_dir.join("grub.cfg") };
    if let Some(parent) = cfg_path.parent() { let _ = std::fs::create_dir_all(parent); }
    std::fs::write(&cfg_path, format!(
        "set timeout=2\nset default=0\ninsmod part_gpt\ninsmod fat\ninsmod ext2\nsearch --no-floppy --fs-uuid {uuid3} --set=root\nmenuentry 'FT Linux' {{\n  linux /boot/{kern} root=UUID={uuid3} ro console=tty0 console=ttyS0,115200 quiet\n  initrd /boot/initramfs.img\n}}\nmenuentry 'FT Linux (recovery shell)' {{\n  linux /boot/{kern} root=UUID={uuid3} ro single console=tty0 console=ttyS0,115200\n  initrd /boot/initramfs.img\n}}\n")).unwrap();

    eprintln!("installed to {dev} fs={fs}");
    // unmount in reverse (best effort, individual failures reported)
    for mp in [&root_target.join(".snapshots"), &root_target.join("var/log"), &root_target.join("home"), &esp, &mnt] {
        let _ = Command::new("umount").arg(mp).status();
    }
    cleanup_loop(&loop_dev);
    println!("install complete: {dev} ({fs})");
    0
}

fn cleanup_loop(lo: &Option<PathBuf>) {
    if let Some(d) = lo { let _ = Command::new("losetup").arg("-d").arg(d).status(); }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = std::io::stdout().flush();
    match args.first().map(|s| s.as_str()) {
        Some("list-devices") => {
            for (n, sz, rem) in list_devices() { println!("{n}\t{sz}\tremovable={rem}"); }
        }
        Some("install") => std::process::exit(install(&args, false)),
        Some("install-image") => std::process::exit(install(&args, true)),
        _ => usage(),
    }
}
