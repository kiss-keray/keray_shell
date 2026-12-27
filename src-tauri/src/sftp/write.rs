use super::{
    posix_parent_dirs,
    TransferFileRes::{self, *},
};
use anyhow::{bail, ensure, Context, Result};
use russh_sftp::{
    client::{error::Error, RawSftpSession},
    protocol::{FileAttributes, OpenFlags, Packet, StatusCode},
};
use std::{future::Future, sync::Arc};
use tokio::task::JoinSet;
use uuid::Uuid;

const RENAME: &str = "posix-rename@openssh.com";

// 只有显式追加和旧版调用方的断点续传可以直接写目标文件。
pub(super) enum WriteMode {
    Append(Option<u64>),
    Replace { id: Uuid, offset: u64, total: u64 },
}

impl WriteMode {
    pub(super) fn replace(total: u64) -> Self {
        Self::Replace {
            id: Uuid::new_v4(),
            offset: 0,
            total,
        }
    }
}

// 仅 NoSuchFile 表示可以新建，权限、连接等错误原样上报。
async fn lookup(sftp: &RawSftpSession, path: &str) -> Result<Option<FileAttributes>> {
    match sftp.lstat(path).await {
        Ok(reply) => Ok(Some(reply.attrs)),
        Err(Error::Status(s)) if s.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// v3 的普通 rename 不保证能覆盖已有文件，绝不先删除再重命名。
async fn replace(sftp: &RawSftpSession, temp: &str, path: &str) -> Result<()> {
    let mut data = Vec::new();
    for name in [temp, path] {
        data.extend_from_slice(&(name.len() as u32).to_be_bytes());
        data.extend_from_slice(name.as_bytes());
    }
    match sftp.extended(RENAME, data).await? {
        Packet::Status(s) if s.status_code == StatusCode::Ok => Ok(()),
        Packet::Status(s) => Err(Error::Status(s).into()),
        _ => bail!("服务器返回了未知的原子替换结果"),
    }
}

pub(super) async fn write_stream<F, Fut, Q>(
    sftp: RawSftpSession,
    path: &str,
    mode: WriteMode,
    read: F,
    progress: Q,
) -> Result<TransferFileRes>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Option<Vec<u8>>, String>>,
    Q: Fn(usize) -> TransferFileRes,
{
    ensure!(!path.ends_with('/') && !path.contains('\0'), "路径错误");
    let sftp = Arc::new(sftp);
    sftp.set_timeout(30);
    let version = sftp.init().await?;
    let supports = |name: &str| version.extensions.get(name).is_some_and(|v| v == "1");
    let mut packet = 32768;
    if supports("limits@openssh.com") {
        let limit = sftp.limits().await?.max_write_len;
        if limit > 0 {
            packet = packet.min(limit as usize);
        }
    }
    for dir in posix_parent_dirs(path).context("路径错误")? {
        if lookup(&sftp, &dir).await?.is_none() {
            if let Err(e) = sftp.mkdir(&dir, FileAttributes::empty()).await {
                // 并发上传可能已创建目录。
                if !sftp.stat(&dir).await.is_ok_and(|a| a.attrs.is_dir()) {
                    return Err(e.into());
                }
            }
        }
    }

    let mut original = None;
    let mut attrs = FileAttributes::empty();
    let (dest, flags) = match mode {
        WriteMode::Append(offset) => {
            let mut flags = OpenFlags::WRITE | OpenFlags::APPEND;
            if offset.is_none() {
                flags |= OpenFlags::CREATE;
            }
            (path.to_owned(), flags)
        }
        WriteMode::Replace { id, offset, .. } => {
            original = lookup(&sftp, path).await?;
            if let Some(old) = &original {
                ensure!(supports(RENAME), "服务器不支持原子覆盖");
                // 拒绝链接、特殊文件和特殊权限位，避免改写链接或复制提权位。
                ensure!(
                    old.permissions.is_some_and(|m| m & 0o177000 == 0o100000)
                        && old.uid.is_some()
                        && old.gid.is_some(),
                    "无法安全保留原文件属性"
                );
                // 目录可写不代表文件可写。只验证写权限，不截断也不追加。
                let probe = sftp
                    .open(path, OpenFlags::WRITE, FileAttributes::empty())
                    .await?;
                sftp.close(probe.handle).await?;
            }
            let (dir, _) = path.rsplit_once('/').context("路径错误")?;
            let temp = format!("{dir}/.keray-{id}.part");
            ensure!(temp != path, "临时文件与目标冲突");
            let flags = if offset == 0 {
                attrs.permissions = Some(0o600);
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE
            } else {
                // 续传只能接着本任务的临时文件写，不能把原文件长度当成进度。
                let part = lookup(&sftp, &temp).await?.context("续传文件不存在")?;
                ensure!(
                    part.permissions.is_some_and(|m| m & 0o177777 == 0o100600)
                        && part.size == Some(offset),
                    "续传文件属性或长度不匹配"
                );
                OpenFlags::WRITE
            };
            (temp, flags)
        }
    };
    let handle = sftp.open(&dest, flags, attrs).await?.handle;
    let transfer: Result<_> = async {
        let initial = sftp.fstat(&handle).await?.attrs;
        let mut size = initial.size.context("远端未返回文件大小")?;
        match mode {
            WriteMode::Replace { offset, .. } | WriteMode::Append(Some(offset)) => {
                ensure!(size == offset, "远端文件长度与续传偏移不符")
            }
            _ => {}
        }
        // 覆盖按偏移并发写，追加必须串行以保证到达顺序。每批确认后再响应暂停。
        let width = if matches!(mode, WriteMode::Append(_)) {
            1
        } else {
            8
        };
        let mut state = progress(0);
        'upload: while matches!(state, Success) {
            let Some(bytes) = read().await.map_err(anyhow::Error::msg)? else {
                break;
            };
            for batch in bytes.chunks(packet * width) {
                let mut writes = JoinSet::new();
                for chunk in batch.chunks(packet) {
                    let session = sftp.clone();
                    let handle = handle.clone();
                    let offset = size;
                    let data = chunk.to_vec();
                    size += data.len() as u64;
                    writes.spawn(async move { session.write(handle, offset, data).await });
                }
                while let Some(reply) = writes.join_next().await {
                    reply??;
                }
                state = progress(batch.len());
                if !matches!(state, Success) {
                    break 'upload;
                }
            }
        }
        if supports("fsync@openssh.com") {
            sftp.fsync(&handle).await?;
        }
        // 本地读到 EOF 或等待同步期间仍可能收到暂停/取消。
        if matches!(state, Success) {
            state = progress(0);
        }
        if matches!(state, Success) {
            if let WriteMode::Replace { total, .. } = mode {
                ensure!(size == total, "上传字节数与文件大小不一致");
            }
            if let Some(old) = &original {
                // 不尝试改变所有权。不能保留 uid/gid 时宁可失败。
                ensure!(
                    initial.uid == old.uid && initial.gid == old.gid,
                    "无法保留原文件所有者或组"
                );
                let mut permissions = FileAttributes::empty();
                permissions.permissions = old.permissions.map(|m| m & 0o777);
                sftp.fsetstat(&handle, permissions).await?;
            }
        }
        Ok((size, state))
    }
    .await;
    let empty_pause = matches!(transfer, Ok((0, Paused)));
    let close = sftp.close(handle).await;
    let result: Result<_> = async {
        let (size, mut state) = transfer?;
        close?;
        let actual = match mode {
            WriteMode::Append(_) => sftp.stat(&dest).await?.attrs,
            WriteMode::Replace { .. } => sftp.lstat(&dest).await?.attrs,
        };
        ensure!(actual.size == Some(size), "远端文件大小与上传字节数不一致");
        // 关闭及校验也可能耗时。最后一次检查取消；此时权限已恢复，暂停则完成本次提交。
        if matches!(state, Success) && matches!(progress(0), Cancelled) {
            state = Cancelled;
        }
        if matches!(mode, WriteMode::Replace { .. }) && matches!(state, Success) {
            if let Some(old) = original {
                ensure!(
                    actual.permissions == old.permissions
                        && actual.uid == old.uid
                        && actual.gid == old.gid,
                    "远端未保留原文件属性"
                );
                // 上传期间如目标变成链接、被替换或修改了属性，不覆盖新的目标。
                let current = sftp.lstat(path).await?.attrs;
                ensure!(
                    current.permissions == old.permissions
                        && current.uid == old.uid
                        && current.gid == old.gid
                        && current.size == old.size
                        && current.mtime == old.mtime,
                    "上传期间目标文件已变化"
                );
                replace(&sftp, &dest, path).await?;
            } else {
                // 部分非标准 v3 服务会直接覆盖同名文件，提交前再次确认没有新目标。
                ensure!(
                    lookup(&sftp, path).await?.is_none(),
                    "上传期间目标文件已创建"
                );
                sftp.rename(&dest, path).await?;
            }
        }
        Ok(state)
    }
    .await;
    // 仅清理本次已打开的临时文件。暂停时保留，供同一任务继续。
    if matches!(mode, WriteMode::Replace { .. })
        && (empty_pause || matches!(result, Err(_) | Ok(Cancelled)))
    {
        if let Err(e) = sftp.remove(&dest).await {
            bail!("清理临时文件失败: {e}，上传结果: {result:?}");
        }
    }
    result
}

#[cfg(all(test, unix))]
#[path = "write_tests.rs"]
mod tests;
