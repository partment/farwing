use super::*;
use crate::account::assist::{AssistRequest, JoinReply};

pub(super) struct AssistConnection {
    request: AssistRequest,
    room: Option<JoinReply>,
}
impl AssistConnection {
    pub(super) async fn join(
        &mut self,
        client: &AuthenticatedClient,
        controller_id: &str,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
    ) -> Result<JoinReply> {
        let mut reply = if let Some(previous) = &self.room {
            report_progress(
                reporter,
                3,
                "恢復遠端協助工作階段",
                "正在更新已授權房間的連線認證資料",
            );
            let mut reply = cancellable(cancel, client.assist_refetch(&previous.token)).await?;
            if !reply.publisher_device_id.is_empty()
                && !previous.publisher_device_id.is_empty()
                && reply.publisher_device_id != previous.publisher_device_id
            {
                bail!("恢復工作階段時目標裝置發生變化，已停止連線");
            }
            if !reply.share_id.is_empty()
                && !previous.share_id.is_empty()
                && reply.share_id != previous.share_id
            {
                bail!("恢復工作階段時遠端協助身分發生變化，已停止連線");
            }
            if reply.publisher_device_id.is_empty() {
                reply.publisher_device_id = previous.publisher_device_id.clone();
            }
            if reply.device_name.is_empty() {
                reply.device_name = previous.device_name.clone();
            }
            if reply.share_id.is_empty() {
                reply.share_id = previous.share_id.clone();
            }
            // Refresh the room while retaining
            // its established device model. An omitted metadata field in
            // this response must not erase the previously verified platform
            // or version; a fresh connection still treats missing platform
            // as unknown and fails validation.
            if reply.publisher_platform == 0 {
                reply.publisher_platform = previous.publisher_platform;
            }
            if reply.publisher_version_name.is_empty() {
                reply.publisher_version_name = previous.publisher_version_name.clone();
            }
            reply
        } else {
            authorize(client, &self.request, reporter, cancel).await?
        };
        reply.validate(controller_id)?;
        if self
            .request
            .expected_publisher_id
            .as_ref()
            .is_some_and(|id| id != &reply.publisher_device_id)
        {
            bail!("該記錄對應的裝置身分發生變化，請重新整理記錄後再試一次");
        }
        if reply.device_name.trim().is_empty() {
            reply.device_name = format!("遠端協助 {}", self.request.connect_id);
        }
        report_progress(
            reporter,
            3,
            "遠端協助已授權",
            format!("{} · {}", reply.device_name, reply.publisher_version_name),
        );
        self.room = Some(reply.clone());
        Ok(reply)
    }

    pub(super) async fn remember_success(&mut self, client: &AuthenticatedClient) -> Result<()> {
        if !self.request.has_code() {
            return Ok(());
        }
        let code = std::mem::take(&mut self.request.connect_code);
        let room = self.room.as_ref().context("沒有已連線的遠端協助工作階段")?;
        client
            .remember_assist_code(
                self.request.connect_id.clone(),
                room.publisher_device_id.clone(),
                code,
            )
            .await
    }
}

pub(super) async fn resolve(
    client: Arc<AuthenticatedClient>,
    alias: &str,
    options: ConnectionMediaOptions,
    request: AssistRequest,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<ResolvedConnection> {
    request.validate()?;
    report_progress(reporter, 1, "驗證本機工作階段", "正在恢復帳號與本機裝置身分");
    client.account_info().await?;
    let controller_device_id = client.device_id();
    crate::account::api::validate_device_id(&controller_device_id)?;
    let (display, warning) = match detect_local_display() {
        Ok(display) => (display, None),
        Err(error) => (
            LocalDisplayInfo::FALLBACK,
            Some(format!("本機顯示器探測失敗：{error}")),
        ),
    };
    let profile = options.resolve(display)?;
    Ok(ResolvedConnection {
        client,
        target_device_id: String::new(),
        controller_device_id,
        profile,
        default_codec: profile.codec,
        transport: options.transport,
        summary: ConnectionSummary {
            alias: alias.into(),
            stream_fps: profile.stream_fps,
            codec: profile.codec.label(),
            display_detection_warning: warning,
        },
        assist: Some(AssistConnection {
            request,
            room: None,
        }),
        preferences: None,
        audio_preferences: None,
        target_platform: 0,
        target_version: String::new(),
        refresh_after_upgrade: false,
        background: None,
        takeover: None,
    })
}

async fn authorize(
    client: &AuthenticatedClient,
    request: &AssistRequest,
    reporter: Option<&ConnectionProgressReporter>,
    cancel: &CancellationToken,
) -> Result<JoinReply> {
    report_progress(reporter, 2, "檢查遠端協助", "正在確認遠端驗證方式");
    let mode = if let Some(mode) = &request.control_mode {
        mode.clone()
    } else {
        let mode = cancellable(cancel, client.assist_mode(&request.connect_id)).await?;
        if !mode.can_remote_control {
            bail!("遠端目前不允許遠端協助");
        }
        mode.control_mode
    };
    let mut dispatched = false;
    let result = async {
        let response = if mode == "by_confirmation" {
            report_progress(
                reporter,
                3,
                "等待遠端確認",
                "請在遠端允許這次連線。關閉此視窗可取消",
            );
            dispatched = true;
            cancellable(cancel, client.assist_confirm(&request.connect_id, "")).await?
        } else {
            if !request.has_code() {
                bail!("請輸入遠端的裝置驗證碼（1133）");
            }
            report_progress(reporter, 3, "驗證裝置驗證碼", "正在請求遠端協助工作階段");
            dispatched = true;
            let response = cancellable(
                cancel,
                client.assist_join(&request.connect_id, &request.connect_code),
            )
            .await?;
            if response.code == 1136 {
                let control_id = response
                    .data
                    .as_ref()
                    .map(|r| r.control_id.as_str())
                    .filter(|id| !id.is_empty())
                    .context("等待確認的回應缺少 control_id，已停止連線")?;
                report_progress(
                    reporter,
                    3,
                    "等待遠端確認",
                    "驗證碼已提交，等待遠端允許這次連線",
                );
                cancellable(
                    cancel,
                    client.assist_confirm(&request.connect_id, control_id),
                )
                .await?
            } else {
                response
            }
        };
        match response.code {
            1131 => bail!("裝置驗證碼不正確（1131）"),
            1133 => bail!("遠端要求重新輸入裝置驗證碼（1133）"),
            _ => response.into_data(),
        }
    }
    .await;
    if dispatched && cancel.is_cancelled() {
        // Withdraw only the request started by this viewer. Never log out or
        // modify the target's allow-assistance settings.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            client.assist_cancel(&request.connect_id),
        )
        .await;
    }
    result
}
