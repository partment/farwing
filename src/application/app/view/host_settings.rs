use super::super::notifications::Settings as NotificationSettings;
use super::*;

fn notification_options(ui: &mut egui::Ui, settings: &mut NotificationSettings) {
    form_row(
        ui,
        "顯示通知",
        "需由你允許或拒絕的遠端協助請求仍會顯示。",
        |ui| {
            crate::ui::controls::switch(ui, &mut settings.enabled);
        },
    );
    ui.add_enabled_ui(settings.enabled, |ui| {
        section(ui, "遠端連線");
        for (label, description, value) in [
            (
                "有人嘗試連線",
                "對方正在要求連線，尚未取得控制權。",
                &mut settings.attempt,
            ),
            (
                "遠端桌面",
                "有人連上這台電腦或連線暫時中斷。",
                &mut settings.desktop,
            ),
            (
                "終端機",
                "有人開啟遠端終端機，或連入本機的終端機。",
                &mut settings.terminal,
            ),
            (
                "連線結束",
                "遠端桌面或終端機連線結束時顯示使用時間。",
                &mut settings.ended,
            ),
            (
                "協助請求處理失敗",
                "無法傳送你的回覆或處理遠端協助請求。",
                &mut settings.feedback,
            ),
        ] {
            form_row(ui, label, description, |ui| {
                crate::ui::controls::switch(ui, value);
            });
        }
        section(ui, "檔案傳輸");
        for (label, description, value) in [
            (
                "傳輸進度",
                "顯示正在接收或傳送的檔案。",
                &mut settings.progress,
            ),
            (
                "傳輸完成",
                "檔案傳輸完成後，可從通知開啟資料夾。",
                &mut settings.complete,
            ),
            (
                "傳輸中斷",
                "檔案傳輸暫停、取消、中斷或失敗。",
                &mut settings.problem,
            ),
        ] {
            form_row(ui, label, description, |ui| {
                crate::ui::controls::switch(ui, value);
            });
        }
    });
}

impl DeviceCenterApp {
    pub(super) fn notifications_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new(Page::Notifications.title())
                .size(theme::TITLE)
                .strong(),
        );
        ui.add_space(18.0);
        crate::ui::controls::page_scroll("center-notifications-scroll").show(ui, |ui| {
            self.notification_delivery(ui);
            let mut settings = self.notifications.settings;
            notification_options(ui, &mut settings);
            if settings != self.notifications.settings {
                self.notifications.set_settings(settings);
            }
        });
    }

    pub(super) fn notification_delivery(&mut self, ui: &mut egui::Ui) {
        #[cfg(not(target_os = "macos"))]
        {
            let mut settings = self.notifications.settings;
            form_row(
                ui,
                "通知方式",
                "系統通知會依照電腦的通知與勿擾設定顯示。",
                |ui| {
                    egui::ComboBox::from_id_salt("remote-notification-mode")
                        .width(238.)
                        .selected_text(settings.mode.label())
                        .show_ui(ui, |ui| {
                            for item in super::super::notifications::Mode::ALL {
                                ui.selectable_value(&mut settings.mode, item, item.label());
                            }
                        });
                },
            );
            if settings != self.notifications.settings {
                self.notifications.set_settings(settings);
            }
        }
        form_row(
            ui,
            "目前的通知",
            "重新顯示仍有效的通知與待確認的請求。",
            |ui| {
                if ui
                    .add_enabled(
                        self.notifications.available(),
                        crate::ui::controls::secondary("檢視通知"),
                    )
                    .clicked()
                {
                    self.notifications.reopen();
                }
            },
        );
        if let Some(error) = &self.notifications.error {
            ui.label(egui::RichText::new(error).color(theme::AMBER));
            if ui.button("再試一次").clicked() {
                self.notifications.set_settings(self.notifications.settings);
            }
        }
    }
    pub(super) fn save_host_settings(&mut self) {
        if self
            .worker
            .commands
            .send(GuiCommand::SaveHostSettings {
                generation: self.login_generation,
            })
            .is_err()
        {
            self.status = StatusMessage::error("設定服務已停止，請重新開啟程式後確認被控端設定");
        }
    }
    pub(super) fn host_settings(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.maintenance_busy(), |ui| {
            self.host_settings_controls(ui)
        });
        self.wol_setup_dialog(ui.ctx());
    }
    fn host_access_settings(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        let guest = host.is_guest();
        let mut files = host.file_transfer_allowed();
        let mut ports = host.port_mapping_allowed();
        let mut power = host.power_allowed();
        let mut wol = host.wol_allowed();
        // 只有这台机器真能开 shell 时才允许；否则开关保留但禁用，并给出原因。
        let terminal_refusal = crate::features::host::terminal::unavailable();
        let terminal_supported = terminal_refusal.is_none();
        let mut terminal = host.terminal_allowed();
        let mut terminal_local = host.terminal_local_allowed();
        let mut clipboard = host.clipboard_settings();
        let before = (
            files,
            ports,
            power,
            wol,
            terminal,
            clipboard,
            terminal_local,
        );
        let enabled = usize::from(clipboard.enabled)
            + usize::from(clipboard.enabled && clipboard.files)
            + if guest {
                0
            } else {
                [
                    files,
                    ports,
                    power,
                    wol,
                    terminal && terminal_supported,
                    terminal_local && terminal_supported,
                ]
                .into_iter()
                .filter(|v| *v)
                .count()
            };
        let total = if guest {
            2
        } else {
            6 + 2 * usize::from(terminal_supported)
        };
        let id = egui::Id::new(("host-access-settings", self.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row(
            ui,
            "存取權限",
            &format!("已開啟 {enabled} / {total} 項"),
            |ui| {
                if ui
                    .add(crate::ui::controls::secondary(if open {
                        "收合"
                    } else {
                        "展開"
                    }))
                    .clicked()
                {
                    open = !open;
                }
            },
        );
        ui.data_mut(|data| data.insert_temp(id, open));
        if open {
            crate::ui::controls::section_frame()
                .inner_margin(theme::DIALOG_MARGIN)
                .show(ui, |ui| {
                    ui.columns(if guest { 1 } else { 2 }, |columns| {
                        let ui = &mut columns[0];
                        ui.label(RichText::new("檔案與剪貼簿").strong());
                        if !guest {
                            ui.checkbox(&mut files, "檔案瀏覽與傳輸");
                        }
                        ui.checkbox(&mut clipboard.enabled, "剪貼簿同步");
                        ui.add_enabled_ui(clipboard.enabled, |ui| {
                            ui.checkbox(&mut clipboard.files, "檔案複製貼上");
                        });
                        if !guest {
                            let ui = &mut columns[1];
                            ui.label(RichText::new("系統與網路").strong());
                            ui.checkbox(&mut power, "關機和重新啟動");
                            ui.checkbox(&mut ports, "連接埠轉送");
                            ui.checkbox(&mut wol, "區域網路喚醒協助");
                            if let Some(reason) = terminal_refusal {
                                ui.add_enabled(false, egui::Checkbox::new(&mut false, "終端機"));
                                ui.label(RichText::new(reason).small().color(MUTED));
                            } else {
                                ui.checkbox(&mut terminal, "終端機");
                                ui.label(
                                    RichText::new("主控端可使用目前的使用者身分在本機執行指令。")
                                        .small()
                                        .color(MUTED),
                                );
                                // 终端下的第二道授权：只有终端本身开着时可用，
                                // 终端一关就随之失效。
                                ui.indent("host-terminal-local", |ui| {
                                    let mut shown = terminal_local && before.4;
                                    ui.add_enabled(
                                        before.4 && terminal,
                                        egui::Checkbox::new(
                                            &mut shown,
                                            "允許連入本機的終端機工作階段",
                                        ),
                                    );
                                    if before.4 && terminal {
                                        terminal_local = shown;
                                    }
                                    ui.label(
                                        RichText::new(if before.4 {
                                            "主控端可以查看並操作你在本機開啟的終端機。"
                                        } else {
                                            "先允許終端機，才能開啟這一項"
                                        })
                                        .small()
                                        .color(MUTED),
                                    );
                                });
                                let running = crate::features::host::terminal::running();
                                if running > 0 {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "終端機工作階段：{running} 個執行中"
                                            ))
                                            .small(),
                                        );
                                        if ui
                                            .add(crate::ui::controls::secondary("結束全部"))
                                            .clicked()
                                        {
                                            crate::features::host::terminal::end_all();
                                        }
                                    });
                                }
                            }
                        }
                    });
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        // A shell is the widest grant on this page: turning it on asks first,
        // and only the confirmation applies it.
        let confirm_id = egui::Id::new(("host-terminal-confirm", self.login_generation));
        if terminal && !before.4 {
            terminal = false;
            ui.data_mut(|data| data.insert_temp(confirm_id, true));
        }
        if ui.data(|data| data.get_temp::<bool>(confirm_id).unwrap_or(false)) {
            match terminal_confirmation(ui.ctx()) {
                Some(true) => {
                    terminal = true;
                    ui.data_mut(|data| data.remove::<bool>(confirm_id));
                }
                Some(false) => ui.data_mut(|data| data.remove::<bool>(confirm_id)),
                None => {}
            }
        }
        // 让主控进本机用户自己的 shell 也要先问一次。
        let local_confirm_id =
            egui::Id::new(("host-terminal-local-confirm", self.login_generation));
        if terminal_local && !before.6 {
            terminal_local = false;
            ui.data_mut(|data| data.insert_temp(local_confirm_id, true));
        }
        if ui.data(|data| data.get_temp::<bool>(local_confirm_id).unwrap_or(false)) {
            match terminal_local_confirmation(ui.ctx()) {
                Some(true) => {
                    terminal_local = true;
                    ui.data_mut(|data| data.remove::<bool>(local_confirm_id));
                }
                Some(false) => ui.data_mut(|data| data.remove::<bool>(local_confirm_id)),
                None => {}
            }
        }
        if !terminal {
            terminal_local = false;
        }
        let results = [
            (files != before.0).then(|| host.set_file_transfer_allowed(files)),
            (ports != before.1).then(|| host.set_port_mapping_allowed(ports)),
            (power != before.2).then(|| host.set_power_allowed(power)),
            (wol != before.3).then(|| host.set_wol_allowed(wol)),
            (terminal != before.4).then(|| host.set_terminal_allowed(terminal)),
            (terminal_local != before.6).then(|| host.set_terminal_local_allowed(terminal_local)),
            (clipboard != before.5).then(|| host.set_clipboard_settings(clipboard)),
        ];
        let mut changed = false;
        for result in results.into_iter().flatten() {
            match result {
                Ok(()) => changed = true,
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if changed {
            self.save_host_settings();
        }
        let status = host.status();
        if let Some(error) = status.clipboard.error {
            ui.colored_label(RED, error);
        }
        if let Some(message) = status.power_message {
            ui.label(RichText::new(message).small().color(MUTED));
        }
    }
    /// 同账号设备的单独许可：总开关是默认值，这里只记住偏离它的选择。
    fn host_device_policies(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        use crate::features::host::policy::DevicePolicy;
        let Some(devices) = self.devices.as_ref() else {
            return;
        };
        let policies = host.device_policies();
        let own = devices.current_device.device_id.clone();
        // 能当主控的不止「我的设备」：账号里的手机、平板、电视都会来连本机，
        // 设备详情页给出的也是同一份全集，这里不能只列一半。
        let mut seen = std::collections::BTreeSet::new();
        let mut candidates: Vec<(String, String)> = Vec::new();
        {
            let mut push = |device: &DeviceInfo| {
                if device.device_id != own && seen.insert(device.device_id.clone()) {
                    candidates.push((device.device_id.clone(), display_alias(device).to_owned()));
                }
            };
            for (_, device) in all_devices(devices) {
                push(device);
            }
            if let Some(catalog) = self.catalog.as_ref() {
                for (_, device) in catalog.groups.entries() {
                    push(device);
                }
            }
        }
        // 表里可能还留着已经不在账号里的设备，至少让它看得见、取消得掉。
        for device in policies.keys() {
            if seen.insert(device.clone()) {
                candidates.push((device.clone(), format!("已移除的裝置 {device}")));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let summary = if policies.is_empty() {
            "全部使用共用設定".to_owned()
        } else {
            format!("{} 台單獨設定", policies.len())
        };
        let id = egui::Id::new(("host-device-policies", self.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row(ui, "裝置權限", &summary, |ui| {
            if ui
                .add(crate::ui::controls::secondary(if open {
                    "收合"
                } else {
                    "展開"
                }))
                .clicked()
            {
                open = !open;
            }
        });
        ui.data_mut(|data| data.insert_temp(id, open));
        // 总开关关着时这里就是白名单：只有被放行的设备能连，本机因此保持在线。
        if !host.allowed() {
            let allowed = policies
                .values()
                .filter(|p| **p == DevicePolicy::Allow)
                .count();
            ui.label(
                RichText::new(if allowed > 0 {
                    format!("「允許遠端控制」已關閉，只有另外授權的 {allowed} 台裝置可以連線。")
                } else {
                    "「允許遠端控制」已關閉。同一帳號的裝置無法連線，遠端協助不受影響。".into()
                })
                .small()
                .color(MUTED),
            );
        }
        if !open {
            return;
        }
        crate::ui::controls::section_frame()
            .inner_margin(theme::DIALOG_MARGIN)
            .show(ui, |ui| {
                for (device, alias) in candidates {
                    let current = policies.get(&device).copied().unwrap_or_default();
                    let mut selected = current;
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(alias).truncate())
                            .on_hover_text(&device);
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            egui::ComboBox::from_id_salt(("host-device-policy", &device))
                                .width(160.0)
                                .selected_text(selected.label())
                                .show_ui(ui, |ui| {
                                    for item in DevicePolicy::ALL {
                                        ui.selectable_value(&mut selected, item, item.label());
                                    }
                                });
                        });
                    });
                    if selected != current {
                        match host.set_device_policy(&device, selected) {
                            Ok(()) => self.save_host_settings(),
                            Err(error) => self.status = StatusMessage::error(error.to_string()),
                        }
                    }
                }
            });
    }
    fn host_settings_controls(&mut self, ui: &mut egui::Ui) {
        section(ui, "被控端設定");
        let host = self.host.clone();
        let mut allowed = host.as_ref().is_some_and(|h| h.allowed());
        form_row(
            ui,
            "允許遠端控制",
            "關閉後，只有下方設為「允許」的裝置可以控制本機。",
            |ui| {
                if ui
                    .add_enabled_ui(host.is_some(), |ui| {
                        crate::ui::controls::switch(ui, &mut allowed)
                    })
                    .inner
                    .changed()
                    && let Some(host) = host.as_ref()
                {
                    host.set_allowed(allowed);
                    self.save_host_settings();
                }
            },
        );
        if let Some(host) = host.as_ref() {
            self.host_device_policies(ui, host);
            if host.request_audio_devices()
                && self
                    .worker
                    .commands
                    .send(GuiCommand::RefreshHostAudioDevices {
                        generation: self.login_generation,
                    })
                    .is_err()
            {
                host.audio_devices_failed();
            }
            self.host_access_settings(ui, host);
            if !host.is_guest() {
                self.wol_setup_entry(ui);
            }
            section(ui, "畫面與聲音");
            let inventory = host.audio_devices();
            let mut quality = host.audio_quality();
            let mut quality_changed = false;
            form_row(
                ui,
                "系統音質",
                "設定本機傳送的系統音質，變更後立即生效。",
                |ui| {
                    quality_changed = crate::ui::controls::audio_quality(ui, &mut quality);
                },
            );
            if quality_changed {
                match host.set_audio_quality(quality) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            let original_defaults = host.audio_defaults();
            let mut selected_defaults = original_defaults;
            form_row(
                ui,
                "預設音訊裝置",
                "調整為虛擬裝置，中斷連線後恢復。修改立即生效",
                |ui| {
                    egui::ComboBox::from_id_salt("host-audio-defaults")
                        .width(238.0)
                        .selected_text(selected_defaults.label())
                        .show_ui(ui, |ui| {
                            for choice in crate::features::host::audio::DefaultDevices::ALL {
                                ui.selectable_value(&mut selected_defaults, choice, choice.label());
                            }
                        });
                },
            );
            if selected_defaults != original_defaults {
                match host.set_audio_defaults(selected_defaults) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            if let Some(error) = host.status().microphone.routing_error {
                ui.colored_label(RED, error);
            }
            let original_device = host.audio_device();
            let mut selected_device = original_device.clone();
            let selected_name = match original_device.as_ref() {
                None => "使用系統預設值".to_owned(),
                Some(device) => inventory
                    .devices
                    .iter()
                    .find(|d| d.id == device.id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| {
                        if inventory.updated.is_some() && inventory.error.is_none() {
                            format!("{}（未連線）", device.name)
                        } else {
                            device.name.clone()
                        }
                    }),
            };
            form_row(ui, "聲音擷取裝置", "切換後立即生效", |ui| {
                egui::ComboBox::from_id_salt("host-audio-device")
                    .width(238.0)
                    .truncate()
                    .selected_text(&selected_name)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected_device, None, "使用系統預設值");
                        for device in &inventory.devices {
                            ui.push_id(&device.id, |ui| {
                                let chosen =
                                    selected_device.as_ref().is_some_and(|d| d.id == device.id);
                                if ui.selectable_label(chosen, &device.name).clicked() {
                                    selected_device = Some(device.clone());
                                }
                            });
                        }
                        if let Some(device) = original_device.as_ref()
                            && !inventory.devices.iter().any(|d| d.id == device.id)
                        {
                            ui.add_enabled(false, egui::Label::new(&selected_name));
                        }
                        if let Some(error) = &inventory.error {
                            ui.colored_label(RED, error);
                        } else if inventory.pending && inventory.updated.is_none() {
                            ui.label("正在讀取裝置…");
                        } else if inventory.devices.is_empty() {
                            ui.label("目前沒有可用播放裝置");
                        }
                    });
            });
            if selected_device != original_device {
                match host.set_audio_device(selected_device) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            use crate::features::host::{EncoderCodec, EncoderMode, EncodingSettings};
            let original = host.encoding_settings();
            let mut selected = original;
            let capabilities = host.capabilities();
            let available = |settings: EncodingSettings| {
                settings.validate().is_ok()
                    && capabilities
                        .as_ref()
                        .is_none_or(|caps| caps.codecs.iter().any(|cap| settings.accepts(cap)))
            };
            form_row(
                ui,
                "官方主控位元率上限",
                "每個螢幕分別計算上限，實際位元率依網路和畫面調整。重新連線後生效。",
                |ui| {
                    let limit = crate::features::stream_control::MAX_CUSTOM_BITRATE_MBPS;
                    let bitrate = &mut selected.official_bitrate_mbps;
                    let input = bitrate.as_mut().map(|mbps| {
                        crate::ui::controls::number_input(
                            ui,
                            vec2(108., crate::ui::theme::CONTROL_HEIGHT),
                            egui::DragValue::new(mbps)
                                .range(1..=limit)
                                .update_while_editing(false)
                                .suffix(" Mbps"),
                        )
                        .on_hover_text(format!("按一下輸入或拖曳調整，範圍 1 到 {limit} Mbps"))
                    });
                    egui::ComboBox::from_id_salt("host-official-bitrate")
                        .width(if bitrate.is_some() { 120. } else { 238. })
                        .selected_text(if bitrate.is_some() {
                            "指定上限"
                        } else {
                            "依主控端設定"
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(bitrate, None, "依主控端設定");
                            for mbps in [20, 50, 100] {
                                ui.selectable_value(bitrate, Some(mbps), format!("{mbps} Mbps"));
                            }
                            let custom = bitrate.is_some_and(|m| !matches!(m, 20 | 50 | 100));
                            if ui.selectable_label(custom, "自訂…").clicked() {
                                if let Some(input) = input {
                                    input.request_focus();
                                } else {
                                    *bitrate = Some(30);
                                }
                            }
                        });
                },
            );
            form_row(
                ui,
                "官方主控影格率上限",
                "實際影格率受螢幕更新率、編解碼能力和網路狀況限制。重新連線後生效。",
                |ui| {
                    use crate::features::host::FrameRateOverride;
                    let rate = &mut selected.official_fps;
                    egui::ComboBox::from_id_salt("host-official-fps")
                        .width(238.)
                        .selected_text(
                            rate.map_or_else(|| "依主控端設定".into(), FrameRateOverride::label),
                        )
                        .show_ui(ui, |ui| {
                            ui.selectable_value(rate, None, "依主控端設定");
                            for choice in FrameRateOverride::ALL {
                                ui.selectable_value(rate, Some(choice), choice.label());
                            }
                        });
                },
            );
            form_row(
                ui,
                "編碼格式",
                if selected.codec == EncoderCodec::Automatic {
                    "主控未指定時使用。重新連線後生效"
                } else {
                    "已固定，可在進階限制中調整"
                },
                |ui| {
                    if selected.codec != EncoderCodec::Automatic {
                        ui.label(selected.codec.label());
                    } else {
                        egui::ComboBox::from_id_salt("host-codec-preferred")
                            .width(238.)
                            .selected_text(selected.preferred_codec.label())
                            .show_ui(ui, |ui| {
                                for codec in crate::media::CodecPreference::PREFERRED {
                                    ui.selectable_value(
                                        &mut selected.preferred_codec,
                                        codec,
                                        codec.label(),
                                    );
                                }
                            });
                    }
                },
            );
            form_row(
                ui,
                "編碼器",
                "無法使用時會自動改用其他選項。重新連線後生效。",
                |ui| {
                    if selected.mode == EncoderMode::Software {
                        ui.label("僅軟體編碼");
                    } else {
                        self.media_inventory
                            .draw(ui, "host-encoder-gpu", &mut selected.gpu, true);
                    }
                },
            );
            form_row(
                ui,
                "GPU 排程",
                if selected.gpu_compatibility {
                    "遇到顯示卡驅動程式凍結時使用。重新連線後生效"
                } else {
                    "改善遊戲滿載時的串流順暢度。重新連線後生效"
                },
                |ui| {
                    egui::ComboBox::from_id_salt("host-gpu-scheduling")
                        .width(238.)
                        .selected_text(if selected.gpu_compatibility {
                            "相容優先"
                        } else {
                            "流暢優先（建議）"
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                false,
                                "流暢優先（建議）",
                            );
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                true,
                                "相容優先",
                            )
                            .on_hover_text("降低 GPU 排程優先順序以相容部分顯示卡驅動程式，遊戲滿載時可能降低串流順暢度。");
                        });
                },
            );
            let restriction = super::super::media_preferences::limits_title(
                selected.mode,
                (selected.codec != EncoderCodec::Automatic).then(|| selected.codec.label()),
            );
            egui::CollapsingHeader::new(restriction)
                .id_salt("host-codec-limits")
                .show(ui, |ui| {
                    form_row(ui, "編碼方式", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-mode")
                            .width(238.)
                            .selected_text(selected.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in EncoderMode::ALL {
                                    ui.add_enabled_ui(
                                        available(EncodingSettings { mode, ..selected }),
                                        |ui| {
                                            ui.selectable_value(
                                                &mut selected.mode,
                                                mode,
                                                mode.label(),
                                            );
                                        },
                                    );
                                }
                            });
                    });
                    form_row(ui, "格式限制", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-codec")
                            .width(238.)
                            .selected_text(if selected.codec == EncoderCodec::Automatic {
                                "不限制"
                            } else {
                                selected.codec.label()
                            })
                            .show_ui(ui, |ui| {
                                for codec in EncoderCodec::ALL {
                                    ui.add_enabled_ui(
                                        available(EncodingSettings { codec, ..selected }),
                                        |ui| {
                                            ui.selectable_value(
                                                &mut selected.codec,
                                                codec,
                                                if codec == EncoderCodec::Automatic {
                                                    "不限制"
                                                } else {
                                                    codec.label()
                                                },
                                            );
                                        },
                                    );
                                }
                            });
                    });
                });
            if selected != original {
                match host.set_encoding_settings(selected) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
        }
        let status = host.as_ref().map(|host| host.status()).unwrap_or_default();

        let message = if status.message.is_empty() {
            "已禁止被控"
        } else {
            &status.message
        };
        let message = if status.saving {
            format!("{message} · 正在儲存設定…")
        } else {
            message.to_owned()
        };
        let action = if status.session_active {
            Some("中斷連線")
        } else if allowed && !status.ready && status.error.is_some() {
            Some("再試一次")
        } else {
            None
        };
        if crate::ui::controls::status_row(
            ui,
            &message,
            if status.connected { GREEN } else { MUTED },
            action,
        ) && let Some(host) = host
        {
            if status.session_active {
                host.disconnect();
            } else {
                host.retry();
            }
        }
        for (source, error) in [
            ("host-settings-error", status.settings_error),
            ("host-session-error", status.error),
        ] {
            // Service maintenance intentionally stops the resident endpoint;
            // its temporary polling failure is not a settings failure.
            if self.maintenance_busy() {
                crate::ui::controls::clear_notice(ui.ctx(), (source, self.login_generation));
                continue;
            }
            crate::ui::controls::observe_notice(
                ui.ctx(),
                (source, self.login_generation),
                "被控端設定",
                crate::ui::controls::DialogIcon::Error,
                error.as_deref(),
            );
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}

/// Asks before the controller may run a shell here: `Some(true)` to allow,
/// `Some(false)` to leave it off, `None` while the dialog is still open.
///
/// 「允许主控接入本机终端会话」的确认，形式与 [`terminal_confirmation`] 相同。
fn terminal_local_confirmation(ctx: &egui::Context) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::new("host-terminal-local-confirm"))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(410.0);
            if crate::ui::controls::dialog_header(
                ui,
                "允許連入本機的終端機工作階段？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                decision = Some(false);
            }
            ui.label(
                "主控裝置能看到並接管你在本機開啟的終端機工作階段，包括螢幕內容和之後輸入的一切，\
                 也能在這些工作階段裡輸入指令、改名或結束它們。只在信任的裝置上開啟。",
            );
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("允許連入").danger(true)),
                Some("取消"),
            );
            if accept {
                decision = Some(true);
            } else if dismiss {
                decision = Some(false);
            }
        });
    if decision.is_none() && response.should_close() {
        decision = Some(false);
    }
    decision
}

fn terminal_confirmation(ctx: &egui::Context) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::new("host-terminal-confirm"))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(410.0);
            if crate::ui::controls::dialog_header(
                ui,
                "允許終端機？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                decision = Some(false);
            }
            ui.label(
                "已授權的主控裝置可使用目前的使用者身分在本機開啟指令列，執行任意指令，\
                 讀取和修改這個使用者能存取的所有檔案。只在信任的裝置上開啟。",
            );
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("允許終端機").danger(true)),
                Some("取消"),
            );
            if accept {
                decision = Some(true);
            } else if dismiss {
                decision = Some(false);
            }
        });
    if decision.is_none() && response.should_close() {
        decision = Some(false);
    }
    decision
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn notification_switches_toggle_independently_at_minimum_width() {
        use egui::{Event, Pos2, Rect};
        let ctx = egui::Context::default();
        configure_visuals(&ctx);
        crate::ui::fonts::install(&ctx);
        let mut settings = NotificationSettings::default();
        let draw = |settings: &mut NotificationSettings, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(740., 1024.))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        notification_options(ui, settings);
                        assert!(ui.min_rect().right() <= 740.);
                    });
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Rect(r) = &shape.shape
                        && r.rect.size() == theme::SWITCH_SIZE
                    {
                        return Some(r.rect.center());
                    }
                    None
                })
                .collect::<Vec<_>>()
        };
        let switches = draw(&mut settings, vec![]);
        assert_eq!(switches.len(), 9);
        let click = |settings: &mut NotificationSettings, pos| {
            let button = |pressed| Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            draw(settings, vec![Event::PointerMoved(pos), button(true)]);
            draw(settings, vec![button(false)]);
        };
        click(&mut settings, switches[6]);
        assert!(!settings.progress && settings.complete && settings.problem);
        click(&mut settings, switches[0]);
        assert!(!settings.enabled);
        click(&mut settings, switches[7]);
        assert!(settings.complete);
        click(&mut settings, switches[0]);
        assert!(settings.enabled && !settings.progress);
    }
}
