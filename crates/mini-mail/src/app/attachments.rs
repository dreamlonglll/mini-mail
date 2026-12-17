use super::*;

impl MailApp {
    pub(super) fn ensure_opened_cache(&mut self, message_id: MessageId) {
        if self
            .opened_cache
            .as_ref()
            .is_some_and(|c| c.message_id == message_id)
        {
            return;
        }
        let body = self.store.body(message_id).ok().flatten();
        let has_body = self.demo_mode || body.is_some();
        let detected_otp = self.message_by_id(message_id).and_then(|msg| {
            let sender_name = msg.from.as_ref().and_then(|a| a.name.as_deref());
            let sender_email = msg.from.as_ref().map(|a| a.email.as_str());
            otp::extract_from_message_with_sender(
                &msg.subject,
                body.as_ref().and_then(|b| b.text.as_deref()),
                body.as_ref().and_then(|b| b.html.as_deref()),
                sender_name,
                sender_email,
            )
        });
        let attachments: Vec<Attachment> = body
            .map(|b| b.attachments)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
            .collect();
        let mut thumbs = HashMap::new();
        for att in &attachments {
            if is_previewable_image(&att.filename, &att.mime_type)
                && att.size <= MAX_THUMB_RAW_BYTES
                && let Ok(Some(data)) = self.store.attachment_data(message_id, att.index)
                && let Some(bmp) =
                    decode_attachment_thumbnail(&att.filename, &att.mime_type, &data.data)
            {
                thumbs.insert(att.index, bmp);
            }
        }
        let calendar_invite = self
            .store
            .extract_message_invite(message_id)
            .ok()
            .flatten()
            .map(|invite| {
                let existing = self
                    .store
                    .find_calendar_event_by_uid(&invite.event.uid)
                    .ok()
                    .flatten();
                let conflicts = self
                    .store
                    .find_conflicting_occurrences(
                        invite.event.start_ts,
                        invite.event.end_ts,
                        Some(&invite.event.uid),
                    )
                    .unwrap_or_default();
                OpenedInviteSnapshot {
                    invite,
                    saved_event_id: existing.as_ref().map(|e| e.id),
                    saved_status: existing.as_ref().map(|e| e.my_status),
                    rsvp_reopened: false,
                    conflicts,
                }
            });
        self.opened_cache = Some(OpenedMessageCache {
            message_id,
            has_body,
            attachments,
            thumbs,
            detected_otp,
            calendar_invite,
        });
    }

    /// 点击附件：可执行类型直接拒绝，其余先展示完整文件名与路径请用户确认。
    pub(super) fn request_open_attachment(
        &mut self,
        ui: &mut Ui<'_>,
        message_id: MessageId,
        index: usize,
        filename: &str,
        size: usize,
    ) {
        let safe = sanitize_filename(filename);
        if !platform::is_safe_to_open_directly(Path::new(&safe)) {
            ui.toast(format!(
                "出于安全考虑，禁止直接运行「{safe}」，请点击右侧下载图标另存为后检查"
            ))
            .warning();
            return;
        }
        self.request_open(
            ui,
            OpenTarget::Attachment {
                message_id,
                index,
                safe_name: safe,
                size,
            },
        );
    }

    /// 把附件写到临时目录并用系统默认程序打开，只在用户确认后调用。
    pub(super) fn open_attachment(
        &mut self,
        ui: &mut Ui<'_>,
        message_id: MessageId,
        index: usize,
        safe_name: &str,
    ) {
        let data = match self.store.attachment_data(message_id, index) {
            Ok(Some(data)) => data,
            Ok(None) => {
                ui.toast(format!("本地未找到附件「{safe_name}」的数据"))
                    .danger();
                return;
            }
            Err(err) => {
                ui.toast(format!("读取附件失败：{err}")).danger();
                return;
            }
        };
        let target = attachment_open_path(message_id, index, safe_name);
        if let Some(dir) = target.parent()
            && let Err(err) = std::fs::create_dir_all(dir)
        {
            ui.toast(format!("创建临时目录失败：{err}")).danger();
            return;
        }
        if let Err(err) = platform::write_file_with_motw(&target, &data.data) {
            ui.toast(format!("写出临时附件失败：{err}")).danger();
            return;
        }
        if let Err(err) = platform::open_file(&target) {
            ui.toast(err).danger();
        }
    }

    pub(super) fn confirm_dangerous_attachment_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_dangerous_attachment.as_ref().map(|pending| {
            let (title, description) = match pending {
                PendingDangerousSave::Single { safe_name, .. } => (
                    format!("确认保存高风险附件「{safe_name}」？"),
                    "此附件扩展名属于可执行程序、脚本或含宏文档，来自邮件的此类文件可能包含恶意代码。保存后将附加系统互联网来源标记（MOTW），请仅在完全确认发件人可信时保存。".to_owned(),
                ),
                PendingDangerousSave::All { dangerous_names, .. } => (
                    "附件中包含高风险文件，确定全部保存？".to_owned(),
                    format!(
                        "检测到以下可执行程序或脚本类附件：{}。请仅在确认发件人可信时保存。",
                        dangerous_names.join("、")
                    ),
                ),
            };
            motion::AlertDialogSpec {
                title,
                description,
                confirm: "仍然保存".to_owned(),
                cancel: "取消".to_owned(),
                danger: true,
            }
        });
        match motion::retained_alert_dialog(ui, DANGEROUS_ATTACHMENT_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some(pending) = self.pending_dangerous_attachment.take() {
                    match pending {
                        PendingDangerousSave::Single {
                            message_id,
                            index,
                            safe_name,
                        } => {
                            self.pending_save_attachment =
                                Some((message_id, index, safe_name.clone()));
                            let dialog = FileDialog::save_file()
                                .title("保存附件")
                                .file_name(safe_name);
                            ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
                        }
                        PendingDangerousSave::All { message_id, .. } => {
                            self.pending_save_all = Some(message_id);
                            let dialog = FileDialog::open_folder().title("选择附件保存目录");
                            ui.show_file_dialog(SAVE_ALL_ATTACHMENTS_DIALOG, dialog);
                        }
                    }
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_dangerous_attachment = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn poll_attachment_dialogs(&mut self, ui: &mut Ui<'_>) {
        match ui.file_dialog_outcome(SAVE_ATTACHMENT_DIALOG) {
            Some(FileDialogOutcome::Chosen([path, ..])) => {
                if let Some((msg_id, idx, initial_name)) = self.pending_save_attachment.take() {
                    match save_attachment_to_path(&self.store, msg_id, idx, &initial_name, path) {
                        Ok(saved_name) => {
                            ui.toast(format!("已保存附件：{saved_name}")).success();
                        }
                        Err(SaveAttachmentError::MissingData) => {
                            ui.toast(format!("本地未找到附件「{initial_name}」的数据"))
                                .danger();
                        }
                        Err(SaveAttachmentError::Read(err)) => {
                            ui.toast(format!("读取附件失败：{err:#}")).danger();
                        }
                        Err(SaveAttachmentError::Write(err)) => {
                            ui.toast(format!("保存附件失败：{err}")).danger();
                        }
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.pending_save_attachment = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.pending_save_attachment = None;
                ui.toast("当前环境无法打开系统文件保存对话框").warning();
            }
            _ => {}
        }

        match ui.file_dialog_outcome(SAVE_ALL_ATTACHMENTS_DIALOG) {
            Some(FileDialogOutcome::Chosen([dir])) => {
                if let Some(msg_id) = self.pending_save_all.take() {
                    let attachments = self
                        .store
                        .body(msg_id)
                        .ok()
                        .flatten()
                        .map(|b| b.attachments)
                        .unwrap_or_default();
                    let mut saved = 0usize;
                    let mut failed = 0usize;
                    for a in attachments
                        .into_iter()
                        .filter(|a| !a.inline || a.content_id.is_none())
                    {
                        match self.store.attachment_data(msg_id, a.index) {
                            Ok(Some(data)) => {
                                let target = unique_path_in_dir(dir, &data.filename);
                                if platform::write_file_with_motw(&target, &data.data).is_ok() {
                                    saved += 1;
                                } else {
                                    failed += 1;
                                }
                            }
                            _ => failed += 1,
                        }
                    }
                    if failed == 0 && saved > 0 {
                        ui.toast(format!("已保存 {saved} 个附件到 {}", dir.display()))
                            .success();
                    } else if saved > 0 {
                        ui.toast(format!("已保存 {saved} 个附件，{failed} 个失败"))
                            .warning();
                    } else {
                        ui.toast("保存附件失败").danger();
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.pending_save_all = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.pending_save_all = None;
                ui.toast("当前环境无法打开系统目录选择对话框").warning();
            }
            _ => {}
        }
    }
}

/// 打开附件时写出的临时文件完整路径（确认弹窗里展示的就是它）。
pub(super) fn attachment_open_path(
    message_id: MessageId,
    index: usize,
    safe_name: &str,
) -> PathBuf {
    std::env::temp_dir()
        .join("mini-mail-attachments")
        .join(format!("msg-{message_id}-{index}"))
        .join(safe_name)
}

pub(super) enum SaveAttachmentError {
    MissingData,
    Read(anyhow::Error),
    Write(std::io::Error),
}

pub(super) fn save_attachment_to_path(
    store: &Store,
    msg_id: MessageId,
    idx: usize,
    initial_name: &str,
    chosen: &Path,
) -> Result<String, SaveAttachmentError> {
    let data = match store.attachment_data(msg_id, idx) {
        Ok(Some(data)) => data,
        Ok(None) => return Err(SaveAttachmentError::MissingData),
        Err(err) => return Err(SaveAttachmentError::Read(err)),
    };
    let target = platform::normalize_save_dialog_path(chosen, initial_name);
    platform::write_file_with_motw(&target, &data.data).map_err(SaveAttachmentError::Write)?;
    let saved_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(&data.filename)
        .to_owned();
    Ok(saved_name)
}

pub(super) fn is_previewable_image(filename: &str, mime_type: &str) -> bool {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
        return true;
    }
    matches!(
        mime_type.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp"
    )
}

pub(super) fn decode_attachment_thumbnail(
    filename: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Option<Bitmap> {
    if bytes.is_empty() || bytes.len() > MAX_THUMB_RAW_BYTES {
        return None;
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mime = mime_type.trim().to_ascii_lowercase();
    let decoded = if ext == "png" || mime == "image/png" {
        Bitmap::from_png(bytes).ok()
    } else if matches!(ext.as_str(), "jpg" | "jpeg")
        || matches!(mime.as_str(), "image/jpeg" | "image/jpg")
    {
        Bitmap::from_jpeg(bytes).ok()
    } else if ext == "webp" || mime == "image/webp" {
        Bitmap::from_webp(bytes).ok()
    } else {
        None
    }?;
    Some(downscale_thumbnail(decoded, MAX_THUMB_SIDE))
}

/// 将大尺寸图片附件按等比盒式滤波降采样到最大边不超过 `max_side` 像素，
/// 避免 12MP 等高像素原图直接常驻数十 MB RGBA 内存。
pub(super) fn downscale_thumbnail(bmp: Bitmap, max_side: u32) -> Bitmap {
    let (src_w, src_h) = bmp.size();
    if src_w == 0 || src_h == 0 || (src_w <= max_side && src_h <= max_side) || max_side == 0 {
        return bmp;
    }
    let scale = (src_w.max(src_h) as f64) / (max_side as f64);
    let dst_w = ((src_w as f64) / scale).round().max(1.0) as u32;
    let dst_h = ((src_h as f64) / scale).round().max(1.0) as u32;
    let src = bmp.rgba();
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
            let mut r = 0u64;
            let mut g = 0u64;
            let mut b = 0u64;
            let mut a = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                let row_off = sy * sw;
                for sx in x0..x1 {
                    let off = (row_off + sx) * 4;
                    r += u64::from(src[off]);
                    g += u64::from(src[off + 1]);
                    b += u64::from(src[off + 2]);
                    a += u64::from(src[off + 3]);
                    count += 1;
                }
            }
            let out = (dy * dw + dx) * 4;
            let denom = count.max(1);
            dst[out] = (r / denom) as u8;
            dst[out + 1] = (g / denom) as u8;
            dst[out + 2] = (b / denom) as u8;
            dst[out + 3] = (a / denom) as u8;
        }
    }
    Bitmap::from_rgba(dst_w, dst_h, dst).unwrap_or(bmp)
}

/// 按附件扩展名挑一个更贴切的图标。
pub(super) fn attachment_icon(filename: &str) -> IconName {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" => IconName::FileImage,
        "zip" | "rar" | "7z" | "gz" | "tar" | "xz" => IconName::FileArchive,
        "mp3" | "wav" | "flac" | "m4a" | "ogg" => IconName::FileAudio,
        "mp4" | "mov" | "avi" | "mkv" | "webm" => IconName::FileVideo,
        "pdf" | "doc" | "docx" | "txt" | "md" | "rtf" | "odt" => IconName::FileText,
        "xls" | "xlsx" | "csv" | "ods" => IconName::FileData,
        _ => IconName::File,
    }
}

/// 清理附件文件名里的路径穿越、Bidi/RLO 控制字符、Windows 保留设备名、非法字符及尾部点空格，确保写入安全。
pub(super) fn sanitize_filename(name: &str) -> String {
    sanitize_attachment_filename(name)
}

/// 在目标目录下为附件分配不覆盖已有文件的路径（重名时依次加 ` (1)`、` (2)`）。
pub(super) fn unique_path_in_dir(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(&safe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&safe);
    let ext = Path::new(&safe).extension().and_then(|s| s.to_str());
    for i in 1..10_000 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
    }
    dir.join(safe)
}
