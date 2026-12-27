use super::*;
use std::{
    cell::Cell,
    fs,
    future::ready,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

// 只通过子进程的标准输入输出跑 OpenSSH SFTP v3，不读取 SSH 配置、不连接网络。
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("keray-sftp-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let fixture = Self(dir);
        fs::write(fixture.path(), b"port=80\n").unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o640)).unwrap();
        fixture
    }

    fn path(&self) -> String {
        self.0.join("配置 file").to_str().unwrap().to_owned()
    }

    fn unchanged(&self) {
        assert_eq!(fs::read(self.path()).unwrap(), b"port=80\n");
        assert_eq!(fs::read_dir(&self.0).unwrap().count(), 1);
    }

    async fn send(&self, mode: WriteMode, bytes: &[u8], args: &[&str]) -> Result<TransferFileRes> {
        let data = Cell::new(Some(bytes.to_vec()));
        write_stream(
            session(args),
            &self.path(),
            mode,
            || ready(Ok(data.take())),
            |_| Success,
        )
        .await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn session(args: &[&str]) -> RawSftpSession {
    let exe = [
        "/usr/libexec/sftp-server",
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/openssh/sftp-server",
    ]
    .into_iter()
    .find(|p| Path::new(p).exists())
    .expect("请安装 OpenSSH sftp-server");
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    RawSftpSession::new(stream)
}

#[tokio::test]
async fn replace_shorter_empty_and_new() -> Result<()> {
    let f = Fixture::new();
    f.send(WriteMode::replace(3), b"abc", &[]).await?;
    assert_eq!(fs::read(f.path())?, b"abc");
    assert_eq!(fs::metadata(f.path())?.permissions().mode() & 0o777, 0o640);
    f.send(WriteMode::replace(0), b"", &[]).await?;
    assert_eq!(fs::metadata(f.path())?.len(), 0);
    fs::remove_file(f.path())?;
    let data = (0..700000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    f.send(WriteMode::replace(data.len() as u64), &data, &[])
        .await?;
    assert_eq!(fs::read(f.path())?, data);
    Ok(())
}

#[tokio::test]
async fn protected_parent_rejects_overwrite_but_allows_append() -> Result<()> {
    let f = Fixture::new();
    fs::set_permissions(&f.0, fs::Permissions::from_mode(0o555))?;
    // root 可绕过目录权限，额外禁止 rename 来模拟只允许写原文件的服务端。
    let args: &[&str] = if fs::File::create(f.0.join("probe")).is_ok() {
        fs::remove_file(f.0.join("probe"))?;
        &["-P", "posix-rename,rename"]
    } else {
        &[]
    };
    assert!(f
        .send(WriteMode::replace(8), b"port=81\n", args)
        .await
        .is_err());
    f.unchanged();
    f.send(WriteMode::Append(None), b"port=81\n", args).await?;
    assert_eq!(fs::read(f.path())?, b"port=80\nport=81\n");
    Ok(())
}

#[tokio::test]
async fn failed_write_close_rename_or_short_source_preserves_original() {
    let f = Fixture::new();
    for request in ["write", "close", "posix-rename", "fsetstat"] {
        assert!(
            f.send(WriteMode::replace(3), b"new", &["-P", request])
                .await
                .is_err(),
            "{request}"
        );
        f.unchanged();
    }
    assert!(f.send(WriteMode::replace(8), b"short", &[]).await.is_err());
    f.unchanged();
    let first = Cell::new(true);
    let result = write_stream(
        session(&[]),
        &f.path(),
        WriteMode::replace(8),
        || {
            ready(if first.replace(false) {
                Ok(Some(vec![1]))
            } else {
                Err("读取失败".into())
            })
        },
        |_| Success,
    )
    .await;
    assert!(result.is_err());
    f.unchanged();
}

#[tokio::test]
async fn resume_uses_staged_bytes_only() -> Result<()> {
    let f = Fixture::new();
    let id = Uuid::new_v4();
    let mode = |offset| WriteMode::Replace {
        id,
        offset,
        total: 6,
    };
    let result = write_stream(
        session(&[]),
        &f.path(),
        mode(0),
        || ready(Ok(Some(b"abc".to_vec()))),
        |n| if n == 0 { Success } else { Paused },
    )
    .await?;
    assert!(matches!(result, Paused));
    assert_eq!(fs::read(f.path())?, b"port=80\n");
    f.send(mode(3), b"def", &[]).await?;
    assert_eq!(fs::read(f.path())?, b"abcdef");
    f.send(WriteMode::Append(Some(6)), b"g", &[]).await?;
    assert_eq!(fs::read(f.path())?, b"abcdefg");
    Ok(())
}

#[tokio::test]
async fn reject_symlink_and_leave_referent_intact() -> Result<()> {
    let f = Fixture::new();
    let target = f.0.join("target");
    fs::rename(f.path(), &target)?;
    symlink(&target, f.path())?;
    assert!(f.send(WriteMode::replace(3), b"new", &[]).await.is_err());
    assert!(fs::symlink_metadata(f.path())?.is_symlink());
    assert_eq!(fs::read(target)?, b"port=80\n");
    Ok(())
}

// 已收到部分数据后取消不能提交，也不应留下临时文件。
#[tokio::test]
async fn cancel_and_bad_resume_leave_original_untouched() -> Result<()> {
    let f = Fixture::new();
    let state = write_stream(
        session(&[]),
        &f.path(),
        WriteMode::replace(6),
        || ready(Ok(Some(b"abc".to_vec()))),
        |n| if n == 0 { Success } else { Cancelled },
    )
    .await?;
    assert!(matches!(state, Cancelled));
    f.unchanged();
    assert!(f
        .send(WriteMode::Append(Some(3)), b"def", &[])
        .await
        .is_err());
    f.unchanged();
    Ok(())
}

// 检查到上传期间新出现的同名文件时，不能将其当作原始目标覆盖。
#[tokio::test]
async fn concurrent_creation_preserves_new_target() -> Result<()> {
    let f = Fixture::new();
    fs::remove_file(f.path())?;
    let data = Cell::new(Some(b"new".to_vec()));
    let result = write_stream(
        session(&[]),
        &f.path(),
        WriteMode::replace(3),
        || ready(Ok(data.take())),
        |n| {
            if n > 0 {
                fs::write(f.path(), b"port=80\n").unwrap();
            }
            Success
        },
    )
    .await;
    assert!(result.is_err());
    f.unchanged();
    Ok(())
}
