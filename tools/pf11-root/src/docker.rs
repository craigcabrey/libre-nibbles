use crate::patch::{
    md5_hex, patch_rcs, validate_arm32_elf, RcsPatchOutcome, DROPBEAR_MAX_BYTES,
    LIBRE_NIBBLES_MAX_BYTES, MTD3_MAX_BYTES, MTD4_MAX_BYTES, SEPCAMERA_MAX_BYTES,
};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

const ALPINE_IMAGE: &str = "alpine:3.20";
const DROPBEAR_VERSION: &str = "2026.95";

pub fn ensure_docker_available() -> Result<()> {
    // Retry briefly so on-demand daemons like OrbStack have time to wake up.
    let mut last_err = String::new();
    for attempt in 0..3 {
        let output = Command::new("docker")
            .arg("info")
            .output()
            .context("invoking docker (is Docker installed and running?)")?;
        if output.status.success() {
            return Ok(());
        }
        last_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    }
    if last_err.is_empty() {
        bail!("docker daemon is not reachable; start OrbStack / Docker Desktop and retry");
    }
    bail!("docker daemon is not reachable ({last_err}); start OrbStack / Docker Desktop and retry")
}

pub fn build_dropbear_armv7(dest: &Path) -> Result<()> {
    ensure_docker_available()?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }

    let tmp_dir = make_temp_dir("dropbear-build")?;
    let script = format!(
        r#"set -eu
apk add --no-cache build-base curl tar bzip2 linux-headers >/dev/null
cd /tmp
curl -fsSL "https://matt.ucc.asn.au/dropbear/releases/dropbear-{DROPBEAR_VERSION}.tar.bz2" -o dropbear.tar.bz2
tar -xjf dropbear.tar.bz2
cd "dropbear-{DROPBEAR_VERSION}"
cat > localoptions.h <<'EOF'
#define DROPBEAR_SMALL_CODE 1
#define NON_INETD_MODE 1
#define INETD_MODE 0
#define DROPBEAR_REEXEC 0
#define DROPBEAR_SVR_MULTIUSER 1
#define DROPBEAR_SVR_PASSWORD_AUTH 1
#define DROPBEAR_SVR_PAM_AUTH 0
#define DROPBEAR_SVR_PUBKEY_AUTH 1
#define DROPBEAR_SVR_PUBKEY_OPTIONS 1
#define DROPBEAR_CLI_PASSWORD_AUTH 0
#define DROPBEAR_CLI_PUBKEY_AUTH 0
#define DROPBEAR_X11FWD 0
#define DROPBEAR_CLI_LOCALTCPFWD 0
#define DROPBEAR_CLI_REMOTETCPFWD 0
#define DROPBEAR_SVR_LOCALTCPFWD 0
#define DROPBEAR_SVR_REMOTETCPFWD 0
#define DROPBEAR_CLI_AGENTFWD 0
#define DROPBEAR_SVR_AGENTFWD 0
#define DROPBEAR_AES128 1
#define DROPBEAR_AES256 1
#define DROPBEAR_ENABLE_CTR_MODE 1
#define DROPBEAR_ENABLE_CBC_MODE 0
#define DROPBEAR_ENABLE_GCM_MODE 0
#define DROPBEAR_CHACHA20POLY1305 1
#define DROPBEAR_SHA1_HMAC 0
#define DROPBEAR_SHA1_96_HMAC 0
#define DROPBEAR_SHA2_256_HMAC 1
#define DROPBEAR_SHA2_512_HMAC 0
#define DROPBEAR_DSS 0
#define DROPBEAR_RSA 0
#define DROPBEAR_ECDSA 1
#define DROPBEAR_ECC_256 1
#define DROPBEAR_ECC_384 0
#define DROPBEAR_ECC_521 0
#define DROPBEAR_ED25519 1
#define DROPBEAR_ECDH 1
#define DROPBEAR_CURVE25519 1
#define DROPBEAR_DH_GROUP1 0
#define DROPBEAR_DH_GROUP14_SHA1 0
#define DROPBEAR_DH_GROUP14_SHA256 0
#define DROPBEAR_DH_GROUP16 0
#define DROPBEAR_SNTRUP761 0
#define DROPBEAR_MLKEM768 0
#define DROPBEAR_SK_KEYS 0
#define DROPBEAR_DELAY_HOSTKEY 0
#define DROPBEAR_USER_ALGO_LIST 0
#define DO_HOST_LOOKUP 0
#define DO_MOTD 0
#define LOG_COMMANDS 0
#define DROPBEAR_SFTPSERVER 0
EOF
./configure --enable-static --disable-zlib --disable-pam --disable-lastlog --disable-utmp --disable-utmpx \
  --disable-wtmp --disable-wtmpx --disable-loginfunc --disable-pututline --disable-pututxline \
  --disable-largefile --enable-bundled-libtom >/dev/null
make PROGRAMS="dropbear" STATIC=1 CFLAGS="-Os -ffunction-sections -fdata-sections -flto" \
  LDFLAGS="-static -Wl,--gc-sections -flto" >/dev/null
strip -s dropbear
cp dropbear /out/dropbear
chmod 755 /out/dropbear
"#
    );

    eprintln!(
        "[docker] Building static ARMv7 dropbear-{DROPBEAR_VERSION} (first run may take ~1-2 min)..."
    );
    let output = Command::new("docker")
        .args(["run", "--rm", "--platform", "linux/arm/v7", "-v"])
        .arg(format!("{}:/out", tmp_dir.display()))
        .arg(ALPINE_IMAGE)
        .args(["sh", "-c", &script])
        .output()
        .context("running docker dropbear build")?;

    let built = tmp_dir.join("dropbear");
    if !output.status.success() || !built.exists() {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!(
            "docker dropbear build failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let data = fs::read(&built).context("reading built dropbear")?;
    validate_arm32_elf(&data, "built dropbear", DROPBEAR_MAX_BYTES)?;
    fs::copy(&built, dest).with_context(|| format!("copying dropbear to {}", dest.display()))?;
    let _ = fs::remove_dir_all(&tmp_dir);
    eprintln!(
        "[docker] Built static ARMv7 dropbear ({} bytes) -> {}",
        data.len(),
        dest.display()
    );
    Ok(())
}

pub fn generate_ecdsa_host_key(dest: &Path) -> Result<()> {
    ensure_docker_available()?;
    let parent = dest
        .parent()
        .context("host key destination has no parent directory")?;
    let filename = dest
        .file_name()
        .context("host key destination has no filename")?
        .to_string_lossy();
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let script = format!(
        "set -eu; apk add --no-cache dropbear >/dev/null; dropbearkey -t ecdsa -s 256 -f '/work/{filename}' >/dev/null; chmod 600 '/work/{filename}'"
    );
    let output = Command::new("docker")
        .args(["run", "--rm", "-v"])
        .arg(format!("{}:/work", parent.display()))
        .arg(ALPINE_IMAGE)
        .args(["sh", "-c", &script])
        .output()
        .context("running docker dropbearkey")?;

    if !output.status.success() || !dest.exists() {
        bail!(
            "failed generating dropbear ECDSA host key:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let meta = fs::metadata(dest)?;
    eprintln!(
        "[docker] Generated ECDSA P-256 host key ({} bytes) -> {}",
        meta.len(),
        dest.display()
    );
    Ok(())
}

#[derive(Debug)]
pub enum RootfsRepackResult {
    AlreadyPatched,
    Patched { size: usize, diff: String },
}

pub fn repack_mtd3_rootfs(
    stock_path: &Path,
    out_path: &Path,
    force: bool,
) -> Result<RootfsRepackResult> {
    ensure_docker_available()?;
    if !stock_path.exists() {
        bail!("stock mtd3 backup not found: {}", stock_path.display());
    }
    let work = make_temp_dir("mtd3-repack")?;
    let res = (|| -> Result<RootfsRepackResult> {
        fs::copy(stock_path, work.join("mtd3_stock.bin"))?;

        // 1. Inspect superblock and extract rcS inside container tmpfs (avoids macOS bind-mount mknod/uid issues)
        let inspect_script = r#"set -eu
apk add --no-cache squashfs-tools >/dev/null
unsquashfs -s /work/mtd3_stock.bin > /work/superblock.txt
unsquashfs -d /tmp/root /work/mtd3_stock.bin etc/init.d/rcS >/dev/null
cp /tmp/root/etc/init.d/rcS /work/rcS.orig
"#;
        docker_run_work(&work, inspect_script)?;

        let inspect_out = fs::read_to_string(work.join("superblock.txt"))?;
        for req in ["SQUASHFS 4:0", "Compression xz", "Block size 65536"] {
            if !inspect_out.contains(req) {
                bail!("unexpected mtd3 SquashFS header (missing '{req}'):\n{inspect_out}");
            }
        }

        let orig_rcs = fs::read_to_string(work.join("rcS.orig")).context("reading unpacked rcS")?;
        let patched_rcs = match patch_rcs(&orig_rcs)? {
            RcsPatchOutcome::AlreadyPatched if !force => {
                return Ok(RootfsRepackResult::AlreadyPatched);
            }
            RcsPatchOutcome::AlreadyPatched => orig_rcs.clone(),
            RcsPatchOutcome::Patched(p) => p,
        };
        fs::write(work.join("rcS.new"), &patched_rcs)?;

        // 2. Full unpack -> apply patched rcS -> diff -> repack inside container /tmp/root
        let repack_script = r#"set -eu
apk add --no-cache squashfs-tools >/dev/null
unsquashfs -d /tmp/root /work/mtd3_stock.bin >/dev/null
cp /work/rcS.new /tmp/root/etc/init.d/rcS
chmod 755 /tmp/root/etc/init.d/rcS
diff -u /work/rcS.orig /work/rcS.new > /work/rcS.diff || true
mksquashfs /tmp/root /work/mtd3_new.sqsh -comp xz -b 65536 -noappend >/dev/null
"#;
        docker_run_work(&work, repack_script)?;

        let diff = fs::read_to_string(work.join("rcS.diff")).unwrap_or_default();
        let new_bytes = fs::read(work.join("mtd3_new.sqsh"))?;
        if new_bytes.len() > MTD3_MAX_BYTES {
            bail!(
                "repacked mtd3 too large: {} bytes (max {} bytes)",
                new_bytes.len(),
                MTD3_MAX_BYTES
            );
        }
        if new_bytes.len() % 4096 != 0 {
            bail!(
                "repacked mtd3 size {} is not a multiple of 4096 bytes",
                new_bytes.len()
            );
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(out_path, &new_bytes)?;
        Ok(RootfsRepackResult::Patched {
            size: new_bytes.len(),
            diff,
        })
    })();
    let _ = fs::remove_dir_all(&work);
    res
}

pub fn repack_mtd4_cusfm(
    stock_path: &Path,
    libre_nibbles_bin: Option<&Path>,
    sepcamera_bin: Option<&Path>,
    out_path: &Path,
) -> Result<usize> {
    if libre_nibbles_bin.is_none() && sepcamera_bin.is_none() {
        bail!("repack_mtd4_cusfm requires at least one of libre_nibbles_bin or sepcamera_bin");
    }
    ensure_docker_available()?;
    if !stock_path.exists() {
        bail!("stock mtd4 backup not found: {}", stock_path.display());
    }
    if let Some(bin_path) = libre_nibbles_bin {
        let bin_bytes =
            fs::read(bin_path).with_context(|| format!("reading {}", bin_path.display()))?;
        validate_arm32_elf(
            &bin_bytes,
            &bin_path.display().to_string(),
            LIBRE_NIBBLES_MAX_BYTES,
        )?;
    }
    let sepcam_md5 = if let Some(sec_path) = sepcamera_bin {
        let sec_bytes =
            fs::read(sec_path).with_context(|| format!("reading {}", sec_path.display()))?;
        validate_arm32_elf(
            &sec_bytes,
            &sec_path.display().to_string(),
            SEPCAMERA_MAX_BYTES,
        )?;
        Some(md5_hex(&sec_bytes))
    } else {
        None
    };

    let work = make_temp_dir("mtd4-repack")?;
    let res = (|| -> Result<usize> {
        fs::copy(stock_path, work.join("mtd4_stock.bin"))?;
        if let Some(bin_path) = libre_nibbles_bin {
            fs::copy(bin_path, work.join("libre-nibbles"))?;
        }
        if let Some(sec_path) = sepcamera_bin {
            fs::copy(sec_path, work.join("sepcamera"))?;
        }

        let mut install_cmds = String::new();
        if libre_nibbles_bin.is_some() {
            install_cmds.push_str(
                "cp /work/libre-nibbles /tmp/root/usr/bin/libre-nibbles\n\
                 chmod 755 /tmp/root/usr/bin/libre-nibbles\n",
            );
        }
        if let Some(ref want_md5) = sepcam_md5 {
            install_cmds.push_str(&format!(
                "cp /work/sepcamera /tmp/root/usr/bin/sepcamera\n\
                 chmod 755 /tmp/root/usr/bin/sepcamera\n\
                 GOT_SEPCAM_MD5=\"$(md5sum /tmp/root/usr/bin/sepcamera | awk '{{print $1}}')\"\n\
                 [ \"$GOT_SEPCAM_MD5\" = \"{want_md5}\" ] || {{ echo \"ERROR: sepcamera md5 mismatch: got $GOT_SEPCAM_MD5 expected {want_md5}\" >&2; exit 1; }}\n"
            ));
        }

        let verify_libre_nibbles = if libre_nibbles_bin.is_some() {
            "printf '%s\\n' \"$LISTING\" | grep -q 'usr/bin/libre-nibbles' || { echo \"ERROR: verification missing libre-nibbles\" >&2; exit 1; }\n"
        } else {
            ""
        };

        // Extract to container /tmp/root (avoids macOS bind-mount uid/devnode issues) and match deploy/pack-cusfm.sh 100%
        let script = format!(
            r#"set -eu
apk add --no-cache squashfs-tools >/dev/null
unsquashfs -d /tmp/root /work/mtd4_stock.bin >/dev/null
[ -e /tmp/root/usr/bin/sepcamera ] || {{ echo "ERROR: missing usr/bin/sepcamera" >&2; exit 1; }}
[ -d /tmp/root/system/modules ] || {{ echo "ERROR: missing system/modules" >&2; exit 1; }}
rm -f \
  /tmp/root/usr/bin/tuyaapp \
  /tmp/root/usr/bin/networksapp \
  /tmp/root/usr/bin/p2papp \
  /tmp/root/system/bin/guide
{install_cmds}mksquashfs /tmp/root /work/mtd4_new.sqsh -comp xz -b 65536 -noappend -all-root >/dev/null
LISTING="$(unsquashfs -ll /work/mtd4_new.sqsh)"
{verify_libre_nibbles}printf '%s\n' "$LISTING" | grep -q 'usr/bin/sepcamera' || {{ echo "ERROR: verification missing sepcamera" >&2; exit 1; }}
if printf '%s\n' "$LISTING" | grep -q 'tuyaapp'; then echo "ERROR: tuyaapp still present" >&2; exit 1; fi
"#
        );
        docker_run_work(&work, &script)?;

        let new_bytes = fs::read(work.join("mtd4_new.sqsh"))?;
        if new_bytes.len() > MTD4_MAX_BYTES {
            bail!(
                "repacked mtd4 too large: {} bytes (max {} bytes)",
                new_bytes.len(),
                MTD4_MAX_BYTES
            );
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(out_path, &new_bytes)?;
        Ok(new_bytes.len())
    })();
    let _ = fs::remove_dir_all(&work);
    res
}

fn docker_run_work(work: &Path, script: &str) -> Result<String> {
    let output = Command::new("docker")
        .args(["run", "--rm", "-v"])
        .arg(format!("{}:/work", work.display()))
        .arg(ALPINE_IMAGE)
        .args(["sh", "-c", script])
        .output()
        .context("running docker container")?;
    if !output.status.success() {
        bail!(
            "docker container failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn make_temp_dir(prefix: &str) -> Result<std::path::PathBuf> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!("pf11-root-{prefix}-{pid}-{nanos}"));
    fs::create_dir_all(&path).with_context(|| format!("creating temp dir {}", path.display()))?;
    Ok(path)
}
