use crate::channel::{server_get_channel_pool, server_model_get_channel, ChannelPoolPermit};
use crate::dto::res::Res;
use crate::sftp::TransferFileRes::{Cancelled, Paused, Success};
use crate::ssh::ServerModel;
use crate::utils::now_millis;
use log::info;
use once_cell::sync::Lazy;
use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::io::SeekFrom;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::{remove_file, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::RwLock;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
mod write;
use write::{write_stream, WriteMode};

static DOWNLOAD_CTRL_STORE: Lazy<RwLock<HashMap<String, Arc<DownloadControl>>>> = Lazy::new(|| {
    // pause/cancel 可能在任务启动前插入控制块；若任务从未启动则无人 Drop，造成泄漏。
    // 首次访问 store 时启动清理任务：每小时扫描一次，移除创建超过 12 小时的条目。
    tokio::spawn(async {
        const INTERVAL_SECS: u64 = 60;
        const EXPIRE_MS: u64 = 12 * 60 * 60 * 1000;
        loop {
            tokio::time::sleep(Duration::from_secs(INTERVAL_SECS)).await;
            let now = now_millis();
            let mut map = DOWNLOAD_CTRL_STORE.write().await;
            let before = map.len();
            map.retain(|_, ctrl| now.saturating_sub(ctrl.create_time) < EXPIRE_MS);
            let removed = before - map.len();
            if removed > 0 {
                info!("清理过期 DownloadControl: {}", removed);
            }
        }
    });
    RwLock::new(HashMap::new())
});

struct DownloadControl {
    paused: AtomicBool,
    cancelled: AtomicBool,
    create_time: u64,
}

impl Default for DownloadControl {
    fn default() -> Self {
        DownloadControl {
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            create_time: now_millis(),
        }
    }
}

struct DownloadControlDrop {
    request_id: String,
}

impl Drop for DownloadControlDrop {
    fn drop(&mut self) {
        let request_id = self.request_id.clone();
        tokio::spawn(async move {
            let mut ctrl_map = DOWNLOAD_CTRL_STORE.write().await;
            ctrl_map.remove(&request_id);
        });
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgressPayload {
    loaded: u64, // 已下载大小
    delta: u64,  // 增量
    total: u64,  // 总大小
}

// 获取下载控制器
async fn with_transfer_ctrl(request_id: &str) -> (Arc<DownloadControl>, DownloadControlDrop) {
    let mut map = DOWNLOAD_CTRL_STORE.write().await;
    let ctrl = map
        .entry(request_id.to_string())
        .or_insert_with(|| Arc::new(DownloadControl::default()))
        .clone();
    (
        ctrl,
        DownloadControlDrop {
            request_id: request_id.to_string(),
        },
    )
}

// 暂停下载
#[tauri::command]
pub async fn transfer_pause(request_id: String) -> Res<()> {
    let mut map = DOWNLOAD_CTRL_STORE.write().await;
    // 可以提前暂停，就算任务还没建立起来。 bug：如果任务一直不启动会造成内存溢出，信号这里添加了但是没地方释放
    let ctrl = map
        .entry(request_id.to_string())
        .or_insert_with(|| Arc::new(DownloadControl::default()))
        .clone();
    ctrl.paused.store(true, Ordering::SeqCst);
    Res::ok()
}

// 取消下载
#[tauri::command]
pub async fn transfer_cancel(request_id: String) -> Res<()> {
    let mut map = DOWNLOAD_CTRL_STORE.write().await;
    let ctrl = map
        .entry(request_id.to_string())
        .or_insert_with(|| Arc::new(DownloadControl::default()))
        .clone();
    ctrl.cancelled.store(true, Ordering::SeqCst);
    Res::ok()
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum TransferFileRes {
    Success,
    Paused,
    Cancelled,
}

fn __emit(
    stream: &tauri::ipc::Channel<DownloadProgressPayload>,
    loaded: &u64,
    delta: &u64,
    total: &u64,
) {
    let payload = DownloadProgressPayload {
        loaded: loaded.clone(),
        delta: delta.clone(),
        total: total.clone(),
    };
    let _ = stream.send(payload);
}
async fn __download_file(
    request_id: &String,
    server_id: &String,
    local_path: &String,
    offset: &u64,
) -> Result<
    (
        File,
        (Channel<Msg>, Option<ChannelPoolPermit>),
        (Arc<DownloadControl>, DownloadControlDrop),
    ),
    String,
> {
    if *offset == 0 {
        // 0的时候如果删除本地文件存在删除本地
        let _ = remove_file(local_path).await.map_err(|_| {});
    }
    // 创建文件并打开文件
    let file_res = OpenOptions::new()
        .create(true)
        .append(true)
        .open(local_path)
        .await;

    let local_file = match file_res {
        Ok(file) => file,
        Err(_) => {
            return Err("打开本地文件失败".into());
        }
    };
    let channel = match server_get_channel_pool(&server_id).await {
        Ok(channel) => channel,
        Err(_) => {
            return Err("服务器连接失败".into());
        }
    };
    let ctrl = with_transfer_ctrl(&request_id).await;
    Ok((local_file, channel, ctrl))
}

// 下载文件  cat方式 （适用任意大小的文件）
// 支持暂停 取消 继续
#[tauri::command]
pub async fn cat_download_file(
    stream: tauri::ipc::Channel<DownloadProgressPayload>,
    request_id: String,
    server_id: String,
    remote_path: String,
    local_path: String,
    offset: u64,
    total: u64,
) -> Res<TransferFileRes> {
    // 通知前端进度
    let emit = |loaded: u64, delta: u64| {
        __emit(&stream, &loaded, &delta, &total);
    };
    let (mut local_file, (mut channel, _permit), (ctrl, _ctrl_drop)) =
        match __download_file(&request_id, &server_id, &local_path, &offset).await {
            Ok(e) => e,
            Err(err) => {
                return Res::fail(&err);
            }
        };
    if ctrl.paused.load(Ordering::SeqCst) {
        return Res::of(Paused);
    }
    if ctrl.cancelled.load(Ordering::SeqCst) {
        return Res::of(Cancelled);
    }
    let remote_path_escaped = remote_path.replace('\'', r#"'\"'\"'"#);
    let cmd = if offset == 0 {
        format!("cat -- '{}'", remote_path_escaped)
    } else {
        format!("tail -c +{} -- '{}'", offset + 1, remote_path_escaped)
    };

    let mut loaded = offset; // 已经下载的大小
    let mut stderr_bytes: Vec<u8> = vec![]; //
    let mut exit_status: Option<u32> = None; // 退出状态
    let mut pending_delta: u64 = 0; // 每次通知的增量
    let mut last_emit_at = Instant::now(); // 上次通知的时间戳

    match channel.exec(true, cmd.as_bytes()).await {
        Ok(_) => {}
        Err(_) => {
            return Res::fail("下载失败");
        }
    }

    loop {
        if ctrl.cancelled.load(Ordering::SeqCst) {
            return Res::of(Cancelled);
        }
        if ctrl.paused.load(Ordering::SeqCst) {
            return Res::of(Paused);
        }
        let Some(msg) = channel.wait().await else {
            break;
        };
        match msg {
            ChannelMsg::Data { ref data } => {
                if data.is_empty() {
                    continue;
                }
                if let Err(_) = local_file.write_all(data).await {
                    return Res::fail("写入本地文件失败");
                }
                let delta = data.len() as u64;
                loaded += delta;
                pending_delta += delta;
                // 进度事件节流，避免前端在高吞吐时被消息风暴阻塞。
                if pending_delta >= 1024 * 1024 || last_emit_at.elapsed().as_millis() >= 120 {
                    emit(loaded, pending_delta);
                    pending_delta = 0;
                    last_emit_at = Instant::now();
                }
            }
            ChannelMsg::ExtendedData { ref data, ext } => {
                if ext == 1 {
                    stderr_bytes.extend(data.iter().copied());
                }
            }
            ChannelMsg::ExitStatus { exit_status: s } => {
                exit_status = Some(s);
            }
            _ => {}
        }
    }
    if let Some(code) = exit_status {
        if code != 0 {
            return Res::fail("下载失败");
        }
    }
    if pending_delta > 0 {
        emit(loaded, pending_delta);
    }
    let _ = local_file.flush().await;
    Res::of(Success)
}

// 下载文件 使用sftp实现  速度比cat_download_file慢
#[tauri::command]
pub async fn download_file(
    stream: tauri::ipc::Channel<DownloadProgressPayload>,
    request_id: String,
    server_id: String,
    remote_path: String,
    local_path: String,
    offset: u64,
    total: u64,
) -> Res<TransferFileRes> {
    let emit = |loaded: u64, delta: u64| {
        __emit(&stream, &loaded, &delta, &total);
    };
    let (local_file, (channel, _permit), (ctrl, _ctrl_drop)) =
        match __download_file(&request_id, &server_id, &local_path, &offset).await {
            Ok(e) => e,
            Err(err) => {
                return Res::fail(&err);
            }
        };
    if ctrl.paused.load(Ordering::SeqCst) {
        return Res::of(Paused);
    }
    if ctrl.cancelled.load(Ordering::SeqCst) {
        return Res::of(Cancelled);
    }
    emit(offset, 0);
    let local_file = Arc::new(Mutex::new(local_file));
    let loaded = Arc::new(AtomicU64::new(offset)); // 已经下载的大小
    let pending_delta = Arc::new(AtomicU64::new(0)); // 每次通知的增量
    let last_emit_at = Arc::new(AtomicU64::new(now_millis())); // 上次通知的时间戳
    let res = Arc::new(AtomicI8::new(1)); // 结束状态 0 暂停 -1 取消 1成功
    match _sftp_read(channel, &remote_path, &offset, |bys| {
        let ctrl = ctrl.clone();
        let local_file = local_file.clone();
        let loaded = loaded.clone();
        let pending_delta = pending_delta.clone();
        let last_emit_at = last_emit_at.clone();
        let res = res.clone();
        async move {
            let cancelled = ctrl.cancelled.load(Ordering::SeqCst);
            let paused = ctrl.paused.load(Ordering::SeqCst);
            if cancelled || paused {
                if cancelled {
                    res.store(-1, Ordering::SeqCst);
                } else {
                    res.store(0, Ordering::SeqCst);
                }
                return Ok(0);
            }
            let mut local_file = local_file.lock().await;
            if let Err(_) = local_file.write_all(&bys).await {
                return Err("写入本地文件失败".into());
            }
            let delta = bys.len() as u64;
            let _loaded = loaded.fetch_add(delta, Ordering::SeqCst) + delta;
            let size = pending_delta.fetch_add(delta, Ordering::SeqCst) + delta;
            let now = now_millis();
            // 进度事件节流，避免前端在高吞吐时被消息风暴阻塞。
            if size >= 1024 * 1024
                || now - last_emit_at.load(Ordering::SeqCst) >= 120
                || delta >= total
            // delta >= total表示下载完成 强制刷新进度
            {
                emit(_loaded, size);
                pending_delta.store(0, Ordering::SeqCst);
                last_emit_at.store(now, Ordering::SeqCst);
            }
            Ok(1)
        }
    })
    .await
    {
        Ok(()) => {
            let n = res.load(Ordering::SeqCst);
            if n == -1 {
                return Res::of(Cancelled);
            }
            if n == 0 {
                return Res::of(Paused);
            }
            Res::of(Success)
        }
        Err(_) => Res::fail("下载失败"),
    }
}

async fn __upload_file(
    request_id: &String,
    server_id: &String,
    local_path: &String,
    offset: u64,
) -> Result<
    (
        File,
        (Channel<Msg>, Option<ChannelPoolPermit>),
        (Arc<DownloadControl>, DownloadControlDrop),
    ),
    String,
> {
    // 远端目录由写入会话创建，本地文件只读打开。
    let mut local_file = match File::open(local_path).await {
        Err(_) => {
            return Err("打开本地文件失败".into());
        }
        Ok(file) => file,
    };
    match local_file.seek(SeekFrom::Start(offset)).await {
        Ok(_) => (),
        Err(_) => {
            return Err("打开本地文件失败".into());
        }
    }
    let channel = match server_get_channel_pool(&server_id).await {
        Ok(channel) => channel,
        Err(_) => {
            return Err("服务器连接失败".into());
        }
    };
    let ctrl = with_transfer_ctrl(&request_id).await;
    Ok((local_file, channel, ctrl))
}

// 上传文件
#[tauri::command]
pub async fn upload_file(
    stream: tauri::ipc::Channel<DownloadProgressPayload>,
    request_id: String,
    server_id: String,
    remote_path: String,
    local_path: String,
    offset: u64,
    total: u64,
    buf_size: usize,
    upload_id: Option<String>,
) -> Res<TransferFileRes> {
    // 空缓冲会被当成读取结束，不能把未传输的文件标记成功。
    if buf_size == 0 || offset > total {
        return Res::fail("上传缓冲大小或续传偏移无效");
    }
    let emit = |loaded: u64, delta: u64| {
        __emit(&stream, &loaded, &delta, &total);
    };
    let (local_file, (channel, _permit), (ctrl, _ctrl_drop)) =
        match __upload_file(&request_id, &server_id, &local_path, offset).await {
            Ok(e) => e,
            Err(err) => {
                return Res::fail(&err);
            }
        };
    if ctrl.paused.load(Ordering::SeqCst) {
        return Res::of(Paused);
    }
    if ctrl.cancelled.load(Ordering::SeqCst) {
        return Res::of(Cancelled);
    }
    emit(offset, 0);
    let local_file = Arc::new(Mutex::new(local_file));
    let loaded = Arc::new(AtomicU64::new(offset));

    // 新版队列用稳定的任务标识续写临时文件，兼容旧调用方的显式续传。
    let mode = match upload_id {
        Some(id) => match uuid::Uuid::parse_str(&id) {
            Ok(id) => WriteMode::Replace { id, offset, total },
            Err(_) => return Res::fail("上传任务标识无效"),
        },
        None if offset > 0 => WriteMode::Append(Some(offset)),
        None => WriteMode::replace(total),
    };
    let transfer = _sftp_write(
        channel,
        &remote_path,
        mode,
        || {
            let local_file = local_file.clone();
            async move {
                let mut local_file = local_file.lock().await;
                let mut buf = vec![0u8; buf_size];
                match local_file.read(&mut buf).await {
                    Ok(n) => {
                        // n=0表述读取结束
                        if n == 0 {
                            return Ok(None);
                        }
                        buf.truncate(n);
                        Ok(Some(buf))
                    }
                    Err(_) => {
                        return Err("读取失败".into());
                    }
                }
            }
        },
        {
            let ctrl = ctrl.clone();
            let loaded = loaded.clone();
            move |n| {
                loaded.fetch_add(n as u64, Ordering::SeqCst);
                let cancelled = ctrl.cancelled.load(Ordering::SeqCst);
                let paused = ctrl.paused.load(Ordering::SeqCst);
                if cancelled {
                    Cancelled
                } else if paused {
                    Paused
                } else {
                    Success
                }
            }
        },
    );
    // 定时器独立于写入等待，每秒采样累计字节数，慢速大块上传也能更新进度。
    tokio::pin!(transfer);
    let period = Duration::from_secs(1);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reported = offset;
    let result = loop {
        tokio::select! {
            result = &mut transfer => break result,
            _ = ticker.tick() => {
                let current = loaded.load(Ordering::SeqCst);
                emit(current, current - reported);
                reported = current;
            }
        }
    };
    // 成功、暂停、取消或失败时补发最后不足一秒的增量，定时器随命令退出。
    let current = loaded.load(Ordering::SeqCst);
    emit(current, current - reported);
    match result {
        Ok(Success) if current != total => Res::fail("上传字节数与文件大小不一致"),
        Ok(state) => Res::of(state),
        Err(e) => Res::fail(e),
    }
}

// 使用server流式读取文件
// 不支持暂停 继续
#[tauri::command]
pub async fn sftp_read(
    server_id: String,
    path: String,
    offset: u64,
    stream: tauri::ipc::Channel<Vec<u8>>,
) -> Res<()> {
    let (channel, _permit) = match server_get_channel_pool(&server_id).await {
        Ok(c) => c,
        Err(e) => return Res::fail(e),
    };
    match _sftp_read(channel, &path, &offset, |bys| {
        let stream = stream.clone();
        async move {
            match stream.send(bys) {
                Ok(_) => Ok(1),
                Err(_) => Err("".into()),
            }
        }
    })
    .await
    {
        Ok(_) => Res::ok(),
        Err(_) => Res::fail("读取失败"),
    }
}

// 上传本地文件
// 不支持暂停 继续
#[tauri::command]
pub async fn sftp_upload_local_file(
    server_id: String,
    remote_path: String,
    local_path: String,
    append: Option<bool>,
    stream: tauri::ipc::Channel<f32>, // 通知进度
) -> Res<()> {
    let (channel, _permit) = match server_get_channel_pool(&server_id).await {
        Ok(c) => c,
        Err(e) => return Res::fail(e),
    };
    let file = match File::open(local_path).await {
        Ok(f) => Arc::new(Mutex::new(f)),
        Err(_) => return Res::fail("本地路径错误"),
    };
    let total;
    {
        let file = file.lock().await;
        total = match file.metadata().await {
            Ok(meta) => meta.len(),
            Err(e) => return Res::fail(e.to_string()),
        };
    }
    let loaded = Arc::new(AtomicU64::new(0));
    let result = _sftp_write(
        channel,
        &remote_path,
        if append.unwrap_or(false) {
            WriteMode::Append(None)
        } else {
            WriteMode::replace(total)
        },
        || {
            let file = file.clone();
            let total = total.clone();
            let stream = stream.clone();
            let loaded = loaded.clone();
            async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut file = file.lock().await;
                match file.read(&mut buf).await {
                    Ok(n) => {
                        if n > 0 {
                            buf.truncate(n); // 别忘了截断
                            let loaded = loaded.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
                            let _ = stream.send(loaded as f32 / total as f32);
                            Ok(Some(buf))
                        } else {
                            // 上传完成
                            let _ = stream.send(1f32);
                            Ok(None)
                        }
                    }
                    _ => Err("读取失败".into()),
                }
            }
        },
        |_| Success,
    )
    .await;
    match result {
        Ok(_) => Res::ok(),
        Err(e) => Res::fail(e),
    }
}

// 直接使用账号密码完整读取
#[tauri::command]
pub async fn one_read_string(
    ip: String,
    port: u16,
    user: String,
    password: String,
    path: String,
) -> Res<String> {
    let mut server = ServerModel::default();
    server.set_ip(ip);
    server.set_port(port);
    server.set_user(user);
    server.set_password(Some(password));
    let (channel, _permit) = match server_get_channel_pool(server.id()).await {
        Ok(c) => c,
        Err(e) => return Res::fail(e),
    };
    let res = Arc::new(Mutex::new(vec![]));
    match _sftp_read(channel, &path, &0, |bys| {
        let res = res.clone();
        async move {
            let mut lock = res.lock().await;
            lock.extend(bys);
            return Ok(1);
        }
    })
    .await
    {
        Ok(_) => {
            let lock = res.lock().await;
            let bytes = lock.clone();
            drop(lock);
            Res::of(String::from_utf8_lossy(&bytes).to_string())
        }
        Err(e) => Res::fail(e.to_string()),
    }
}

// 直接使用账号密码完整写入
#[tauri::command]
pub async fn one_write_string(
    ip: String,
    port: u16,
    user: String,
    password: String,
    path: String,
    content: String,
) -> Res<()> {
    let mut server = ServerModel::default();
    server.set_ip(ip);
    server.set_port(port);
    server.set_user(user);
    server.set_password(Some(password));
    let channel = match server_model_get_channel(&server).await {
        Ok((_, channel)) => channel,
        Err(e) => return Res::fail(e),
    };
    let ok = Arc::new(AtomicBool::new(false));
    match _sftp_write(
        channel,
        &path,
        WriteMode::replace(content.len() as u64),
        || {
            let ok = ok.clone();
            let content = content.clone();
            async move {
                if ok.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                ok.store(true, Ordering::Relaxed);
                Ok(Some(content.into_bytes()))
            }
        },
        |_| Success,
    )
    .await
    {
        Ok(_) => {
            return Res::ok();
        }
        Err(e) => Res::fail(e),
    }
}

// 流式读取文件
async fn _sftp_read<F, Fut>(
    channel: Channel<Msg>,
    path: &String,
    offset: &u64,
    call: F,
) -> Result<(), String>
where
    F: Fn(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<u8 /* 0停止 1继续*/, String>>,
{
    channel.request_subsystem(true, "sftp").await.unwrap();
    let sftp = SftpSession::new(channel.into_stream()).await.map_err(|e| {
        info!("SftpSession创建失败 {:?}", e);
        "通道创建失败".to_string()
    })?;
    let mut file = sftp.open_with_flags(path, OpenFlags::READ).await.unwrap();
    file.seek(SeekFrom::Start(*offset)).await.unwrap();
    // 读写异步
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(10);
    let write_flag = Arc::new(AtomicBool::new(true));
    let write_flag1 = write_flag.clone();
    let future: JoinHandle<Result<(), String>> = tokio::spawn(async move {
        loop {
            if !write_flag1.load(Ordering::Relaxed) {
                // 外部写入失败 直接返回OK
                break;
            }
            let mut buf = vec![0u8; 10 * 1024 * 1024];
            match file.read(&mut buf).await {
                Ok(n) => {
                    if n > 0 {
                        buf.truncate(n);
                        let _ = tx.send(buf).await.map_err(|_| {});
                    } else {
                        break;
                    }
                }
                Err(_) => return Err("读取失败".into()),
            }
        }
        drop(tx);
        Ok(())
    });
    loop {
        let data = rx.recv().await;
        if let Some(bys) = data {
            match call(bys).await {
                Ok(n) => {
                    if n == 0 {
                        // 前端暂停了 通知异步线程结束不要再读了
                        write_flag.store(false, Ordering::Relaxed);
                        break;
                    }
                }
                // 回调写入失败了  直接返回错误
                Err(e) => {
                    // 通知异步线程写入失败  不要再读了
                    write_flag.store(false, Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
        // 读取完成或者失败了  直接使用future的返回
        else {
            break;
        }
    }
    drop(rx);
    future.await.unwrap_or_else(|_| Err("读取失败".into()))
}

// 写入统一经由同一个 SFTP 会话完成，禁止先删除原文件。
async fn _sftp_write<F, Fut, Q>(
    channel: Channel<Msg>,
    path: &str,
    mode: WriteMode,
    call: F,
    process_call: Q,
) -> Result<TransferFileRes, String>
where
    Q: Fn(usize) -> TransferFileRes,
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Option<Vec<u8>>, String>>,
{
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| e.to_string())?;
    let sftp = russh_sftp::client::RawSftpSession::new(channel.into_stream());
    write_stream(sftp, path, mode, call, process_call)
        .await
        .map_err(|e| format!("SFTP 写入失败: {e:#}"))
}

// 远程路径一律当 POSIX 字符串处理
fn posix_parent_dirs(file_path: &str) -> Option<Vec<String>> {
    let path = file_path.trim_end_matches('/');
    let parent = path.rsplit_once('/')?.0; // "/a/b/c/file" -> "/a/b/c"
    if parent.is_empty() || parent == "/" {
        return Some(vec![]);
    }
    let mut dirs = vec![];
    let mut acc = String::new();
    for part in parent.split('/').filter(|s| !s.is_empty()) {
        acc = if acc.is_empty() {
            // 相对路径的父目录不能在根目录下创建。
            if path.starts_with('/') {
                format!("/{part}")
            } else {
                part.to_owned()
            }
        } else {
            format!("{acc}/{part}") // -> "/a/b"
        };
        dirs.push(acc.clone());
    }
    Some(dirs) // ["/a", "/a/b", "/a/b/c"]
}
