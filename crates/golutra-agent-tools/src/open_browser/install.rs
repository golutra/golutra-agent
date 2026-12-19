//! 首次获准调用时安装固定版本。下载地址、签名身份和安装路径均不接受模型输入。
use std::{fs, io, os::unix::fs::PermissionsExt, path::Path};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::*;

const VERSION: &str = "0.3.6";
pub(super) const APP: &str = "open-browser.app";
const ROOT: &str = "Contents/Resources/app";
const RELEASE: &str = "https://github.com/seekskyworld/open-browser/releases";
#[cfg(target_arch = "aarch64")]
const PACKAGE: (&str, u64, &str) = (
    "arm64",
    222647523,
    "8079bb169179e8165c8486546262a5ace1a0ade2ae274b302594fe8edd49b01b",
);
#[cfg(target_arch = "x86_64")]
const PACKAGE: (&str, u64, &str) = (
    "x64",
    245651651,
    "018044252c098c8a178168135e8413dab31d5901a20c19244f8d2f940cdc92e1",
);

pub(super) fn locations() -> impl Iterator<Item = PathBuf> {
    std::iter::once(PathBuf::from("/Applications"))
        .chain(std::env::home_dir().map(|home| home.join("Applications")))
}

pub(super) fn installed(parent: &Path) -> Option<Launcher> {
    Launcher::from_root(parent.join(APP).join(ROOT))
}

pub(super) async fn ensure(cancel: &CancellationToken) -> Result<Launcher, ToolError> {
    // 仅系统目录不可写时才使用用户的“应用程序”，绝不提权或替换已有应用。
    let mut result = Err(io::Error::other("No Applications directory"));
    for (index, parent) in locations().enumerate() {
        if index > 0
            && let Err(error) = fs::create_dir_all(&parent)
        {
            result = Err(error);
            break;
        }
        result = install_in(&parent, cancel).await;
        if !matches!(&result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied) {
            break;
        }
    }
    result.map_err(|e| ToolError::Execution(format!(
        "Open Browser installation failed ({e}). Install manually from {RELEASE}/tag/v{VERSION}."
    )))
}

async fn install_in(parent: &Path, cancel: &CancellationToken) -> io::Result<Launcher> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    let _guard = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(io::Error::other("cancelled")),
        guard = LOCK.lock() => guard,
    };
    let dest = parent.join(APP);
    match dest.symlink_metadata() {
        Ok(_) => {
            return installed(parent).ok_or_else(|| {
                io::Error::other(format!(
                    "Existing {} is invalid, please repair it",
                    dest.display()
                ))
            });
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let stage = tempfile::Builder::new()
        .prefix(".golutra-open-browser-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let archive = stage.path().join("browser.zip");
    let app = stage.path().join(APP);
    let (arch, size, digest) = PACKAGE;
    let url = format!("{RELEASE}/download/v{VERSION}/open-browser-macos-{arch}.zip");
    run(
        Command::new("/usr/bin/curl")
            .args([
                "-q",
                "--fail",
                "--silent",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "15",
                "--max-time",
                "300",
                "--max-filesize",
                &size.to_string(),
                "--output",
            ])
            .arg(&archive)
            .arg(url),
        cancel,
    )
    .await?;
    verify_archive(&archive, size, digest, cancel).await?;
    run(
        Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(stage.path()),
        cancel,
    )
    .await?;
    const SIGNATURE: &str = r#"-R=anchor apple generic and identifier "local.open-browser.desktop" and certificate leaf[subject.OU] = "82T9SX2M8C""#;
    run(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", SIGNATURE])
            .arg(&app),
        cancel,
    )
    .await?;
    let root = app.join(ROOT);
    let manifest: Value = serde_json::from_slice(&fs::read(root.join("package.json"))?)?;
    if manifest["version"] != VERSION
        || !app.join("Contents/Resources/node/bin/node").is_file()
        || installed(stage.path()).is_none()
    {
        return Err(io::Error::other("Invalid Open Browser package"));
    }
    if cancel.is_cancelled() {
        return Err(io::Error::other("cancelled"));
    }
    // 暂存目录与目标同卷。跨进程竞争时只接受已完整安装的胜者。
    match renameat_with(CWD, &app, CWD, &dest, RenameFlags::NOREPLACE) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {
            installed(parent).ok_or_else(|| io::Error::other("Installed browser unavailable"))
        }
        Err(e) => Err(e.into()),
    }
}

async fn verify_archive(
    path: &Path,
    size: u64,
    digest: &str,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    if file.metadata().await?.len() == size {
        loop {
            if cancel.is_cancelled() {
                return Err(io::Error::other("cancelled"));
            }
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                if format!("{:x}", hash.finalize()) == digest {
                    return Ok(());
                }
                break;
            }
            hash.update(&buffer[..n]);
        }
    }
    Err(io::Error::other("Open Browser archive verification failed"))
}

async fn run(cmd: &mut Command, cancel: &CancellationToken) -> io::Result<()> {
    cmd.env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    // 仅下载时继承系统代理配置。不要传递模型凭据、脚本或 curl 配置。
    if cmd.as_std().get_program() == "/usr/bin/curl" {
        for key in [
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let status = tokio::select! {
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            return Err(io::Error::other("cancelled"));
        },
        status = child.wait() => status?,
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "{}: {status}",
            cmd.as_std().get_program().to_string_lossy()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_corruption_cancellation_and_existing_apps() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let dest = dir.path().join(APP);
        fs::write(&dest, b"keep").unwrap();
        assert!(verify_archive(&dest, 4, PACKAGE.2, &cancel).await.is_err());
        assert!(install_in(dir.path(), &cancel).await.is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
        fs::remove_file(&dest).unwrap();
        cancel.cancel();
        assert!(install_in(dir.path(), &cancel).await.is_err());
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[tokio::test]
    #[ignore = "下载官方应用到临时目录并验证原生接口"]
    async fn downloads_and_reuses_signed_app() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cancel = CancellationToken::new();
        let first = install_in(dir.path(), &cancel).await?;
        let second = install_in(dir.path(), &cancel).await?;
        assert_eq!(first.root, second.root);
        assert_eq!(dir.path().read_dir()?.count(), 1);
        let (ok, bytes) = first.run("schema", b"{}", cancel).await?;
        assert!(ok);
        assert!(decode("schema", &json!({"method":"activity"}), ok, &bytes).is_ok());
        Ok(())
    }
}
