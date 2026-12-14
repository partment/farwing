use super::*;
use crate::application::app::updates::State;

#[derive(Clone, Copy)]
pub(super) enum LegalDocument {
    License,
    ThirdParty,
}

impl DeviceCenterApp {
    pub(super) fn about_page(&mut self, ui: &mut egui::Ui) {
        if self.center_ui.legal_document.is_some() {
            self.legal_document(ui);
            return;
        }
        ui.label(RichText::new("關於").size(crate::ui::theme::TITLE).strong());
        ui.add_space(28.0);
        crate::ui::controls::page_scroll("about-page").show(ui, |ui| {
            ui.horizontal(|ui| {
                let (icon, _) = ui.allocate_exact_size(vec2(88.0, 88.0), Sense::hover());
                crate::ui::branding::paint(ui.painter(), icon, &self.brand_texture);
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.add_space(5.0);
                    ui.label(
                        RichText::new(crate::APP_NAME)
                            .size(crate::ui::theme::TITLE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("相容 UU 遠端通訊協定的獨立第三方 Rust 用戶端")
                            .size(crate::ui::theme::BODY)
                            .color(MUTED),
                    );
                    ui.label(
                        RichText::new(format!(
                            "v{}  ·  {} {}",
                            env!("CARGO_PKG_VERSION"),
                            if cfg!(target_os = "macos") {
                                "macOS"
                            } else if cfg!(target_os = "linux") {
                                "Linux"
                            } else {
                                "Windows"
                            },
                            std::env::consts::ARCH
                        ))
                        .size(crate::ui::theme::SMALL)
                        .color(MUTED),
                    );
                });
            });

            ui.add_space(28.0);
            ui.separator();
            ui.add_space(20.0);
            self.about_updates(ui);
            ui.add_space(20.0);
            ui.separator();
            ui.add_space(20.0);

            ui.label(
                RichText::new("專案連結")
                    .size(crate::ui::theme::SECTION)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.hyperlink_to("GitHub 專案", "https://github.com/djkcyl/openuuyc");
                ui.add_space(16.0);
                ui.hyperlink_to("版本發布", "https://github.com/djkcyl/openuuyc/releases");
            });

            ui.add_space(28.0);
            ui.label(
                RichText::new("著作權、通訊協定與授權")
                    .size(crate::ui::theme::SECTION)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("本專案不代表網易，也不主張擁有 UU 的通訊協定、軟體或商標權。")
                    .size(crate::ui::theme::COMPACT_TEXT)
                    .color(MUTED),
            );
            ui.label(
                RichText::new(
                    "包含 FFmpeg 派生元件（LGPL-2.1-or-later）。第三方署名與授權獨立適用。",
                )
                .size(crate::ui::theme::COMPACT_TEXT)
                .color(MUTED),
            );
            ui.horizontal_wrapped(|ui| {
                if ui.link("著作權與授權聲明").clicked() {
                    self.center_ui.legal_document = Some(LegalDocument::License);
                }
                ui.add_space(16.0);
                if ui.link("第三方來源與授權").clicked() {
                    self.center_ui.legal_document = Some(LegalDocument::ThirdParty);
                }
            });
        });
    }

    fn legal_document(&mut self, ui: &mut egui::Ui) {
        let Some(document) = self.center_ui.legal_document else {
            return;
        };
        let (title, text) = match document {
            LegalDocument::License => ("著作權與授權聲明", include_str!("../../../../LICENSE")),
            LegalDocument::ThirdParty => (
                "第三方聲明與授權條款",
                concat!(
                    include_str!("../../../../THIRD_PARTY_NOTICES"),
                    "\n\nAppendix: SpeexDSP BSD license (Rust resampler adaptation)\n\n",
                    include_str!("../../../media/audio/COPYING.SpeexDSP"),
                    "\n\nAppendix: GNU LGPL 2.1 (covered components are licensed LGPL-2.1-or-later)\n\n",
                    include_str!("../../../media/decoder/COPYING.FFmpeg"),
                    "\n\nAppendix: OpenUUYC Display attribution and Microsoft Public License\n\n",
                    include_str!("../../../../drivers/display/UPSTREAM.md"),
                    "\n\n",
                    include_str!("../../../../drivers/display/LICENSE"),
                    "\n\nAppendix: OpenUUYC Audio attribution\n\n",
                    include_str!("../../../../drivers/audio/UPSTREAM.md"),
                    "\n\nAppendix: OxideAV MIT license (retained AVC/HEVC syntax primitives)\n\n",
                    include_str!("../../../../crates/codec/kernels/h264/COPYING.OxideAV"),
                    "\n\nAppendix: AV1 syntax (ChromiumOS adaptation, BSD-3-Clause)\n\n",
                    include_str!(
                        "../../../../crates/codec/kernels/av1/licenses/COPYING.ChromiumOS"
                    ),
                    "\n\nAppendix: AV1 syntax validation (dav1d adaptation)\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.dav1d"),
                    "\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rav1d"),
                    "\n\nAppendix: AV1 Rust decoder API (MIT)\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rust-api"),
                    "\n\nAppendix: AV1 decoder SIMD contributions\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rav1e"),
                    "\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/PATENTS.rav1e"),
                    "\n\n--- Bundled fonts ---\n\n",
                    include_str!("../../../../assets/fonts/LICENSE")
                ),
            ),
        };
        let back = crate::ui::controls::back_button(ui, "返回關於").clicked();
        ui.add_space(12.0);
        ui.label(RichText::new(title).size(theme::DIALOG_TITLE).strong());
        if back || ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.center_ui.legal_document = None;
            ui.ctx().request_repaint();
            return;
        }
        ui.add_space(18.0);
        ui.separator();
        ui.add_space(18.0);
        crate::ui::controls::page_scroll(("legal-page", title)).show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(crate::ui::theme::BODY))
                    .wrap()
                    .selectable(true),
            );
        });
    }

    fn about_updates(&mut self, ui: &mut egui::Ui) {
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "client-update-error",
            "檢查更新失敗",
            crate::ui::controls::DialogIcon::Error,
            match &self.updates.state {
                State::Failed(error) => Some(error.as_str()),
                _ => None,
            },
        );
        let (message, color, destination) = match &self.updates.state {
            State::Checking => (
                format!("正在檢查最新{}…", self.updates.release_label()),
                MUTED,
                None,
            ),
            State::Current => (
                format!("已是最新{}", self.updates.release_label()),
                GREEN,
                None,
            ),
            State::Ahead => (
                format!("目前版本高於已發布的最新{}", self.updates.release_label()),
                MUTED,
                None,
            ),
            State::NoRelease => (
                format!("目前沒有公開{}", self.updates.release_label()),
                MUTED,
                None,
            ),
            State::Failed(_) => ("未能檢查更新".into(), MUTED, None),
            State::Disabled => ("本分支不檢查上游的發布".into(), MUTED, None),
            State::Available {
                version,
                url,
                prerelease,
                ..
            } => (
                format!(
                    "發現{} v{version}",
                    if *prerelease {
                        "測試版"
                    } else {
                        "新版本"
                    }
                ),
                BLUE,
                Some(url.clone()),
            ),
        };
        let checking = matches!(self.updates.state, State::Checking);
        let disabled = matches!(self.updates.state, State::Disabled);
        let wait = self.updates.retry_wait();
        let enabled = !checking && !disabled && (destination.is_some() || wait == 0);
        let button = if destination.is_some() {
            "查看新版本"
        } else if checking {
            "檢查中…"
        } else {
            "檢查更新"
        };
        let mut clicked = false;
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::hover());
        let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(row));
        row_ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let response = ui.add_enabled(enabled, primary(button));
            clicked = response.clicked();
            if !enabled && !checking {
                response.on_disabled_hover_text(if disabled {
                    "本分支不檢查上游的發布".to_owned()
                } else {
                    format!("{wait} 秒後可重新檢查")
                });
            }
            ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                ui.label(RichText::new("軟體更新").size(theme::SECTION).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(&message)
                            .size(theme::COMPACT_TEXT)
                            .color(color),
                    )
                    .truncate(),
                )
                .on_hover_text(&message);
            });
        });
        if clicked {
            if destination.is_some() {
                self.updates.dialog_open = true;
            } else {
                self.updates.request(ui.ctx());
            }
        }
        if !disabled {
            let mut allow = self.updates.allow_prerelease();
            form_row_content(
                ui,
                "允許測試版",
                "檢查 alpha、beta、rc 等測試版更新",
                |ui| {
                    if crate::ui::controls::switch(ui, &mut allow).changed() {
                        let _ = self.updates.set_allow_prerelease(allow, ui.ctx());
                    }
                },
            );
            if let Some(error) = &self.updates.settings_error {
                ui.colored_label(AMBER, error);
            }
        }
    }
}
