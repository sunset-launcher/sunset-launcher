use super::*;
use crate::friends::{
    authenticate_github_admin_token, derive_pair_secret, friend_code_hash,
    start_github_device_login, FriendsCommand, ALLOWED_ADMIN_GITHUB_LOGIN,
};
use crate::sounds::{play_audio_file_async, play_builtin_sound_async, BuiltinSound};
use crate::storage::{delete_github_admin_secret, normalize_friend_code, save_friends};
use crate::tray::is_native_tray_supported;

impl McLauncherApp {
    pub(super) fn push_sound_log(&mut self, line: String) {
        if self.friend_sound_log.len() >= 20 {
            self.friend_sound_log.pop_front();
        }
        let ts = chrono::Local::now().format("%H:%M:%S");
        self.friend_sound_log.push_back(format!("[{ts}] {line}"));
    }

    pub(super) fn is_local_admin(&self) -> bool {
        self.friends_store
            .admin_session
            .as_ref()
            .is_some_and(|s| s.login.eq_ignore_ascii_case(ALLOWED_ADMIN_GITHUB_LOGIN))
    }

    pub(super) fn sync_friends_config(&self) {
        self.friends_service.send(FriendsCommand::UpdateConfig {
            enabled: self.settings.friends_enabled,
            offline_mode: self.settings.offline_mode,
            allow_sounds: self.settings.allow_friend_sounds,
            volume_pct: self.settings.friend_sound_volume,
            broker_addr: self.settings.friends_broker_addr.clone(),
            my_code: self.friends_store.my_code.clone(),
            display_name: self.effective_friend_display_name(),
            is_admin: self.is_local_admin(),
        });
    }

    pub(super) fn sync_friends_list(&self) {
        let pending_outgoing: Vec<PendingFriendRequest> = self
            .friends_store
            .pending_requests
            .iter()
            .filter(|r| !r.incoming)
            .cloned()
            .collect();
        self.friends_service.send(FriendsCommand::SyncFriends {
            friends: self.friends_store.friends.clone(),
            pending_outgoing,
        });
    }

    pub(super) fn sync_friends_activity(&self) {
        if let Some(rg) = self.running_games.values().next() {
            if let Some(p) = self.profiles.iter().find(|p| p.id == rg.profile_id) {
                self.friends_service.send(FriendsCommand::UpdateActivity {
                    playing_instance: Some(p.name.clone()),
                    playing_version: Some(p.version_id.clone()),
                });
                return;
            }
        }
        self.friends_service.send(FriendsCommand::UpdateActivity {
            playing_instance: None,
            playing_version: None,
        });
    }

    fn effective_friend_display_name(&self) -> String {
        let custom = self.friends_store.display_name.trim();
        if !custom.is_empty() {
            return custom.to_string();
        }
        self.active_account()
            .map(|a| a.username.clone())
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "Player".to_string())
    }

    pub(super) fn friend_status_of(&self, code: &str) -> FriendRuntimeStatus {
        let norm = normalize_friend_code(code);
        if let Some((status, ts)) = self.friends_runtime.get(&norm) {
            if ts.elapsed() <= std::time::Duration::from_secs(75) {
                return status.clone();
            }
        }
        FriendRuntimeStatus::Offline
    }

    pub(super) fn incoming_friend_requests_count(&self) -> usize {
        self.friends_store
            .pending_requests
            .iter()
            .filter(|r| r.incoming)
            .count()
    }

    pub(super) fn any_friend_online(&self) -> bool {
        self.friends_store
            .friends
            .iter()
            .any(|f| self.friend_status_of(&f.code) != FriendRuntimeStatus::Offline)
    }

    pub(super) fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if !is_native_tray_supported() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            return;
        }
        self.in_tray = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn admin_selected_targets(&self) -> Vec<FriendEntry> {
        if let Some(ref target_code) = self.admin_sound_target {
            let norm = normalize_friend_code(target_code);
            return self
                .friends_store
                .friends
                .iter()
                .filter(|f| normalize_friend_code(&f.code) == norm)
                .cloned()
                .collect();
        }
        self.friends_store
            .friends
            .iter()
            .filter(|f| self.friend_status_of(&f.code) != FriendRuntimeStatus::Offline)
            .cloned()
            .collect()
    }

    pub(super) fn start_github_token_login(&mut self) {
        if self.gh_admin_busy {
            return;
        }
        let token = self.gh_admin_token_input.trim().to_string();
        if token.is_empty() {
            self.gh_admin_error = Some("Enter a GitHub token".to_string());
            return;
        }
        self.gh_admin_busy = true;
        self.gh_admin_error = None;
        let my_code = self.friends_store.my_code.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = authenticate_github_admin_token(&token, &my_code);
            let _ = tx.send(WorkerEvent::GithubAdminLoginFinished(res));
        });
    }

    pub(super) fn start_github_device_flow_login(&mut self) {
        if self.gh_admin_busy {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.gh_admin_cancel = Some(Arc::clone(&cancel));
        self.gh_admin_busy = true;
        self.gh_admin_error = None;
        self.gh_device_code = None;
        start_github_device_login(
            self.gh_admin_client_id.clone(),
            self.friends_store.my_code.clone(),
            cancel,
            self.tx.clone(),
        );
    }

    pub(super) fn logout_github_admin(&mut self) {
        self.friends_store.admin_session = None;
        self.gh_admin_token_input.clear();
        self.gh_device_code = None;
        self.gh_admin_error = None;
        delete_github_admin_secret();
        let _ = save_friends(&self.paths, &self.friends_store);
        self.sync_friends_config();
    }

    pub(super) fn render_github_admin_auth_section(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        card_w: f32,
    ) {
        let lang = self.settings.language;
        let is_admin = self.is_local_admin();

        ui.horizontal(|ui| {
            let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
            draw_icon(ui.painter(), ic_rect, Icon::Shield, accent());
            section_header(ui, tr(lang, "admin.title"));
        });
        ui.add_space(4.0);

        if !is_admin {
            ui.label(
                egui::RichText::new(tr(lang, "admin.desc"))
                    .small()
                    .color(text_secondary()),
            );
            ui.add_space(8.0);
            if let Some(ref err) = self.gh_admin_error {
                ui_alert_banner(ui, AlertKind::Error, err, card_w);
                ui.add_space(6.0);
            }
            ui_wrap_row(ui, 28.0, |ui| {
                if ui_button_icon(
                    ui,
                    "gh_open_token_page_btn",
                    Some(Icon::External),
                    tr(lang, "admin.get_token"),
                    ButtonVariant::Secondary,
                    true,
                    28.0,
                )
                .clicked()
                {
                    ctx.open_url(egui::OpenUrl::new_tab(
                        "https://github.com/settings/tokens/new?scopes=gist,read:user&description=Sunset+Launcher+Admin",
                    ));
                }
                if ui_text_input(
                    ui,
                    "gh_admin_token_in",
                    &mut self.gh_admin_token_input,
                    "ghp_...",
                    (card_w - 280.0).clamp(150.0, 280.0),
                    true,
                )
                .lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                {
                    self.start_github_token_login();
                }
                if ui_button_icon(
                    ui,
                    "gh_admin_login_btn",
                    Some(Icon::Shield),
                    tr(lang, "admin.login"),
                    ButtonVariant::Primary,
                    !self.gh_admin_busy,
                    28.0,
                )
                .clicked()
                {
                    self.start_github_token_login();
                }
            });

            ui.add_space(6.0);
            ui_checkbox(
                ui,
                "gh_show_device_flow_chk",
                &mut self.gh_show_device_flow,
                "GitHub OAuth Device Flow (Client ID)",
            );
            if self.gh_show_device_flow {
                ui.add_space(4.0);
                ui_wrap_row(ui, 28.0, |ui| {
                    ui_text_input(
                        ui,
                        "gh_client_id_in",
                        &mut self.gh_admin_client_id,
                        "Iv1....",
                        200.0,
                        false,
                    );
                    if ui_button(
                        ui,
                        "gh_device_start_btn",
                        tr(lang, "admin.login"),
                        ButtonVariant::Secondary,
                        !self.gh_admin_busy,
                        28.0,
                    )
                    .clicked()
                    {
                        self.start_github_device_flow_login();
                    }
                });
                if let Some(ref dc) = self.gh_device_code {
                    ui.add_space(4.0);
                    ui_wrap_row(ui, 26.0, |ui| {
                        ui.label(egui::RichText::new(&dc.message).small());
                        badge(ui, &dc.user_code, true);
                        if ui_button(
                            ui,
                            "gh_dc_open_btn",
                            tr(lang, "btn.open"),
                            ButtonVariant::Secondary,
                            true,
                            24.0,
                        )
                        .clicked()
                        {
                            ctx.copy_text(dc.user_code.clone());
                            ctx.open_url(egui::OpenUrl::new_tab(&dc.verification_uri));
                        }
                    });
                }
            }
        } else {
            let session_proof_ok = self
                .friends_store
                .admin_session
                .as_ref()
                .is_some_and(|s| s.proof_published);
            ui_wrap_row(ui, 28.0, |ui| {
                badge_sized(ui, "@sunset-launcher", true, 24.0, None);
                badge_sized(
                    ui,
                    if session_proof_ok {
                        tr(lang, "admin.proof_ok")
                    } else {
                        tr(lang, "admin.proof_missing")
                    },
                    session_proof_ok,
                    24.0,
                    None,
                );
                if ui_button(
                    ui,
                    "settings_gh_admin_logout_btn",
                    tr(lang, "admin.logout"),
                    ButtonVariant::Subtle,
                    true,
                    26.0,
                )
                .clicked()
                {
                    self.logout_github_admin();
                }
            });
        }
    }

    pub(super) fn render_friends_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let lang = self.settings.language;

        ui_toolbar_row(ui, CTL_HEIGHT, |ui| {
            page_heading(ui, tr(lang, "nav.friends"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if is_native_tray_supported()
                    && ui_button(
                        ui,
                        "friends_hide_tray_btn",
                        tr(lang, "tray.hide_btn"),
                        ButtonVariant::Secondary,
                        true,
                        28.0,
                    )
                    .clicked()
                {
                    self.hide_to_tray(ctx);
                }

                let status_label = if self.friends_connected {
                    tr(lang, "friends.relay_online")
                } else {
                    tr(lang, "friends.relay_offline")
                };
                badge_sized(ui, status_label, self.friends_connected, 24.0, None);
            });
        });
        ui.add_space(10.0);

        bounded_scroll(ui, "friends_page_scroll", |ui| {
            let card_w = (ui.available_width() - 32.0).max(180.0);

            if let Some(ref err) = self.friends_conn_error {
                if self.settings.friends_enabled
                    && !self.settings.offline_mode
                    && !self.friends_connected
                {
                    ui_alert_banner(ui, AlertKind::Warning, err, card_w);
                    ui.add_space(8.0);
                }
            }

            // 1. My Profile & Add Friend
            card_frame(false, 0.0).show(ui, |ui| {
                ui.set_min_width(card_w);
                ui.set_max_width(card_w);
                section_header(ui, tr(lang, "friends.my_profile"));
                ui.add_space(4.0);

                ui_wrap_row(ui, 28.0, |ui| {
                    ui.label(
                        egui::RichText::new(tr(lang, "friends.display_name"))
                            .small()
                            .color(text_secondary()),
                    );
                    if ui_text_input(
                        ui,
                        "friends_display_name_in",
                        &mut self.friends_store.display_name,
                        "Player",
                        (card_w - 180.0).clamp(130.0, 220.0),
                        false,
                    )
                    .changed()
                    {
                        let _ = save_friends(&self.paths, &self.friends_store);
                        self.sync_friends_config();
                    }
                });

                ui.add_space(8.0);
                ui_wrap_row(ui, 28.0, |ui| {
                    ui.label(
                        egui::RichText::new(tr(lang, "friends.my_code"))
                            .small()
                            .color(text_secondary()),
                    );
                    badge(ui, &self.friends_store.my_code, true);
                    if ui_button_icon(
                        ui,
                        "copy_my_friend_code_btn",
                        Some(Icon::Copy),
                        tr(lang, "btn.copy"),
                        ButtonVariant::Secondary,
                        true,
                        26.0,
                    )
                    .clicked()
                    {
                        ctx.copy_text(self.friends_store.my_code.clone());
                        self.show_toast(ctx, tr(lang, "friends.code_copied").to_string());
                        anim::emit_ring(ctx, anim::pointer_or_center(ctx), accent(), 26.0);
                    }
                });

                ui.add_space(10.0);
                ui_wrap_row(ui, 28.0, |ui| {
                    let add_w = (card_w - 160.0).clamp(150.0, 280.0);
                    let resp = ui_text_input(
                        ui,
                        "friends_add_code_in",
                        &mut self.friends_add_code_input,
                        tr(lang, "friends.add_hint"),
                        add_w,
                        false,
                    );
                    let submitted =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let can_add =
                        !self.friends_add_code_input.trim().is_empty() && self.friends_connected;
                    if ui_button_icon(
                        ui,
                        "friends_add_send_btn",
                        Some(Icon::Plus),
                        tr(lang, "btn.add"),
                        ButtonVariant::Primary,
                        can_add,
                        28.0,
                    )
                    .clicked()
                        || (submitted && can_add)
                    {
                        let target = normalize_friend_code(&self.friends_add_code_input);
                        let my_norm = normalize_friend_code(&self.friends_store.my_code);
                        if target.is_empty() || target == my_norm {
                            self.show_toast(ctx, "Invalid friend code".to_string());
                        } else if self
                            .friends_store
                            .friends
                            .iter()
                            .any(|f| normalize_friend_code(&f.code) == target)
                        {
                            self.show_toast(ctx, "Already in friends list".to_string());
                        } else {
                            let secret_a = uuid::Uuid::new_v4().to_string();
                            self.friends_store
                                .pending_requests
                                .retain(|r| normalize_friend_code(&r.from_code) != target);
                            self.friends_store
                                .pending_requests
                                .push(PendingFriendRequest {
                                    from_code: target.clone(),
                                    from_name: target.clone(),
                                    secret_a: secret_a.clone(),
                                    received_at: chrono::Utc::now().to_rfc3339(),
                                    incoming: false,
                                });
                            let _ = save_friends(&self.paths, &self.friends_store);
                            self.sync_friends_list();
                            self.friends_service
                                .send(FriendsCommand::SendFriendRequest {
                                    target_code: target,
                                    secret_a,
                                });
                            self.friends_add_code_input.clear();
                            self.show_toast(ctx, tr(lang, "friends.request_sent").to_string());
                            anim::emit_burst(ctx, anim::pointer_or_center(ctx), accent(), 8);
                        }
                    }
                });
            });
            ui.add_space(12.0);

            // 2. Pending Requests
            if !self.friends_store.pending_requests.is_empty() {
                let mut accept_req: Option<PendingFriendRequest> = None;
                let mut remove_req_code: Option<(String, bool)> = None;
                card_frame(false, 0.0).show(ui, |ui| {
                    ui.set_min_width(card_w);
                    ui.set_max_width(card_w);
                    section_header(ui, tr(lang, "friends.requests"));
                    ui.add_space(4.0);
                    for (idx, req) in self.friends_store.pending_requests.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.set_max_width(card_w);
                            let (av_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                            draw_player_pixel_avatar(
                                ui.painter(),
                                av_rect,
                                &req.from_name,
                                accent(),
                            );
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(&req.from_name).strong());
                                ui.label(
                                    egui::RichText::new(&req.from_code)
                                        .monospace()
                                        .small()
                                        .color(text_muted()),
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if req.incoming {
                                        if ui_button_icon(
                                            ui,
                                            ("req_decline", idx),
                                            Some(Icon::Close),
                                            tr(lang, "friends.decline"),
                                            ButtonVariant::Danger,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            remove_req_code = Some((req.from_code.clone(), true));
                                        }
                                        if ui_button_icon(
                                            ui,
                                            ("req_accept", idx),
                                            Some(Icon::Check),
                                            tr(lang, "friends.accept"),
                                            ButtonVariant::Primary,
                                            self.friends_connected,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            accept_req = Some(req.clone());
                                        }
                                    } else {
                                        if ui_button(
                                            ui,
                                            ("req_cancel", idx),
                                            tr(lang, "btn.cancel"),
                                            ButtonVariant::Subtle,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            remove_req_code = Some((req.from_code.clone(), false));
                                        }
                                        badge(ui, tr(lang, "friends.outgoing"), false);
                                    }
                                },
                            );
                        });
                        if idx + 1 < self.friends_store.pending_requests.len() {
                            ui.add_space(6.0);
                        }
                    }
                });
                ui.add_space(12.0);

                if let Some(req) = accept_req {
                    let secret_b = uuid::Uuid::new_v4().to_string();
                    let pair_secret = derive_pair_secret(&req.secret_a, &secret_b);
                    let norm = normalize_friend_code(&req.from_code);
                    self.friends_store
                        .pending_requests
                        .retain(|r| normalize_friend_code(&r.from_code) != norm);
                    if !self
                        .friends_store
                        .friends
                        .iter()
                        .any(|f| normalize_friend_code(&f.code) == norm)
                    {
                        self.friends_store.friends.push(FriendEntry {
                            code: norm.clone(),
                            display_name: req.from_name.clone(),
                            pair_secret,
                            added_at: chrono::Utc::now().to_rfc3339(),
                            is_verified_admin: false,
                            allow_sounds_manual: false,
                        });
                    }
                    let _ = save_friends(&self.paths, &self.friends_store);
                    self.friends_service.send(FriendsCommand::SendFriendAccept {
                        target_code: norm.clone(),
                        secret_a: req.secret_a,
                        secret_b,
                    });
                    let sender_hash = friend_code_hash(&norm)[..16].to_string();
                    self.friends_service
                        .send(FriendsCommand::ClearInboxSlot { sender_hash });
                    self.sync_friends_list();
                    anim::emit_burst(ctx, anim::pointer_or_center(ctx), accent(), 10);
                }
                if let Some((code, was_incoming)) = remove_req_code {
                    let norm = normalize_friend_code(&code);
                    self.friends_store
                        .pending_requests
                        .retain(|r| normalize_friend_code(&r.from_code) != norm);
                    let _ = save_friends(&self.paths, &self.friends_store);
                    if was_incoming {
                        let sender_hash = friend_code_hash(&norm)[..16].to_string();
                        self.friends_service
                            .send(FriendsCommand::ClearInboxSlot { sender_hash });
                    }
                    self.sync_friends_list();
                }
            }

            // 3. Friends List
            let mut friend_to_remove: Option<FriendEntry> = None;
            let mut friend_to_target: Option<String> = None;
            let is_admin = self.is_local_admin();

            card_frame(false, 0.0).show(ui, |ui| {
                ui.set_min_width(card_w);
                ui.set_max_width(card_w);
                section_header(ui, tr(lang, "friends.list_title"));
                ui.add_space(4.0);

                if self.friends_store.friends.is_empty() {
                    ui.label(
                        egui::RichText::new(tr(lang, "friends.empty"))
                            .small()
                            .color(text_muted()),
                    );
                } else {
                    let mut indices: Vec<usize> = (0..self.friends_store.friends.len()).collect();
                    indices.sort_by_key(|&i| {
                        let online = self.friend_status_of(&self.friends_store.friends[i].code)
                            != FriendRuntimeStatus::Offline;
                        (
                            !online,
                            self.friends_store.friends[i].display_name.to_lowercase(),
                        )
                    });

                    for (row_idx, f_idx) in indices.into_iter().enumerate() {
                        let f = self.friends_store.friends[f_idx].clone();
                        let status = self.friend_status_of(&f.code);
                        let is_online = status != FriendRuntimeStatus::Offline;

                        ui.horizontal(|ui| {
                            ui.set_max_width(card_w);
                            let (av_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                            draw_player_pixel_avatar(
                                ui.painter(),
                                av_rect,
                                &f.display_name,
                                accent(),
                            );
                            let dot_pos = Pos2::new(av_rect.right() - 2.0, av_rect.bottom() - 2.0);
                            if is_online {
                                draw_running_pulse_dot(ui, dot_pos, 4.0, accent(), bg_card());
                            } else {
                                ui.painter().circle_filled(dot_pos, 4.0, text_muted());
                                ui.painter().circle_stroke(
                                    dot_pos,
                                    4.0,
                                    Stroke::new(1.0_f32, bg_card()),
                                );
                            }

                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(&f.display_name).strong());
                                    if f.is_verified_admin {
                                        badge_sized(ui, tr(lang, "admin.badge"), true, 18.0, None);
                                    }
                                });
                                let status_text = match &status {
                                    FriendRuntimeStatus::Offline => {
                                        tr(lang, "friends.status_offline").to_string()
                                    }
                                    FriendRuntimeStatus::Online => {
                                        tr(lang, "friends.status_online").to_string()
                                    }
                                    FriendRuntimeStatus::Playing { instance, version } => {
                                        if version.is_empty() {
                                            instance.clone()
                                        } else {
                                            format!("{instance} ({version})")
                                        }
                                    }
                                };
                                ui.label(
                                    egui::RichText::new(format!("{status_text} • {}", f.code))
                                        .small()
                                        .color(if is_online {
                                            accent_text()
                                        } else {
                                            text_muted()
                                        }),
                                );
                            });

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if ui_icon_button(
                                        ui,
                                        ("friend_rm", f_idx),
                                        Icon::Trash,
                                        tr(lang, "btn.remove"),
                                        ButtonVariant::Danger,
                                        true,
                                        26.0,
                                    )
                                    .clicked()
                                    {
                                        friend_to_remove = Some(f.clone());
                                    }
                                    if is_admin
                                        && ui_icon_button(
                                            ui,
                                            ("friend_target_snd", f_idx),
                                            Icon::Volume,
                                            tr(lang, "admin.target"),
                                            ButtonVariant::Secondary,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                    {
                                        friend_to_target = Some(f.code.clone());
                                    }
                                },
                            );
                        });
                        if row_idx + 1 < self.friends_store.friends.len() {
                            ui.add_space(6.0);
                        }
                    }
                }
            });
            ui.add_space(12.0);

            if let Some(code) = friend_to_target {
                self.admin_sound_target = Some(code);
            }
            if let Some(f) = friend_to_remove {
                let norm = normalize_friend_code(&f.code);
                self.friends_store
                    .friends
                    .retain(|x| normalize_friend_code(&x.code) != norm);
                self.friends_runtime.remove(&norm);
                if self.admin_sound_target.as_deref() == Some(f.code.as_str()) {
                    self.admin_sound_target = None;
                }
                let _ = save_friends(&self.paths, &self.friends_store);
                self.friends_service
                    .send(FriendsCommand::RemoveFriend { friend: f });
                self.sync_friends_list();
            }

            // 4. Creator Admin Panel (hidden for default users; unlocked after GitHub auth in Settings)
            if is_admin {
                card_frame(true, 0.0).show(ui, |ui| {
                    ui.set_min_width(card_w);
                    ui.set_max_width(card_w);
                    ui.horizontal(|ui| {
                        let (ic_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        draw_icon(ui.painter(), ic_rect, Icon::Shield, accent());
                        section_header(ui, tr(lang, "admin.title"));
                    });
                    ui.add_space(4.0);

                    let session_proof_ok = self
                        .friends_store
                        .admin_session
                        .as_ref()
                        .is_some_and(|s| s.proof_published);
                    ui_wrap_row(ui, 28.0, |ui| {
                        badge_sized(ui, "@sunset-launcher", true, 24.0, None);
                        badge_sized(
                            ui,
                            if session_proof_ok {
                                tr(lang, "admin.proof_ok")
                            } else {
                                tr(lang, "admin.proof_missing")
                            },
                            session_proof_ok,
                            24.0,
                            None,
                        );
                        if ui_button(
                            ui,
                            "gh_admin_logout_btn",
                            tr(lang, "admin.logout"),
                            ButtonVariant::Subtle,
                            true,
                            26.0,
                        )
                        .clicked()
                        {
                            self.logout_github_admin();
                        }
                    });

                    ui.add_space(10.0);
                    // Target selector
                    let current_target_label = match &self.admin_sound_target {
                        None => tr(lang, "admin.target_all").to_string(),
                        Some(code) => self
                            .friends_store
                            .friends
                            .iter()
                            .find(|f| f.code == *code)
                            .map(|f| format!("{} ({})", f.display_name, f.code))
                            .unwrap_or_else(|| code.clone()),
                    };
                    ui_wrap_row(ui, 28.0, |ui| {
                        ui.label(
                            egui::RichText::new(tr(lang, "admin.target"))
                                .small()
                                .color(text_secondary()),
                        );
                        egui::ComboBox::from_id_salt("admin_sound_target_combo")
                            .selected_text(current_target_label)
                            .width((card_w - 140.0).clamp(160.0, 320.0))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.admin_sound_target,
                                    None,
                                    tr(lang, "admin.target_all"),
                                );
                                for f in &self.friends_store.friends {
                                    let online = self.friend_status_of(&f.code)
                                        != FriendRuntimeStatus::Offline;
                                    let prefix = if online { "● " } else { "○ " };
                                    ui.selectable_value(
                                        &mut self.admin_sound_target,
                                        Some(f.code.clone()),
                                        format!("{prefix}{} ({})", f.display_name, f.code),
                                    );
                                }
                            });
                    });

                    ui.add_space(10.0);
                    // Built-in soundboard grid
                    let cols: usize = if card_w >= 680.0 {
                        4
                    } else if card_w >= 460.0 {
                        2
                    } else {
                        1
                    };
                    let cell_w = ((card_w - 16.0 - 8.0 * (cols.saturating_sub(1) as f32))
                        / cols as f32)
                        .max(120.0);
                    let targets = self.admin_selected_targets();
                    let can_send = self.friends_connected && !targets.is_empty();

                    egui::Grid::new("admin_builtin_sounds_grid")
                        .num_columns(cols)
                        .spacing([8.0, 8.0])
                        .show(ui, |ui| {
                            for (idx, snd) in BuiltinSound::ALL.into_iter().enumerate() {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(cell_w, 30.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let label = tr(lang, snd.i18n_key());
                                        if ui_button_icon(
                                            ui,
                                            ("admin_snd_send", snd.id()),
                                            Some(Icon::Volume),
                                            label,
                                            ButtonVariant::Secondary,
                                            can_send,
                                            28.0,
                                        )
                                        .clicked()
                                        {
                                            self.friends_service.send(
                                                FriendsCommand::SendBuiltinSound {
                                                    targets: targets.clone(),
                                                    sound: snd,
                                                },
                                            );
                                            anim::emit_ring(
                                                ctx,
                                                anim::pointer_or_center(ctx),
                                                accent(),
                                                26.0,
                                            );
                                        }
                                        if ui_icon_button(
                                            ui,
                                            ("admin_snd_prev", snd.id()),
                                            Icon::Play,
                                            "Preview",
                                            ButtonVariant::Subtle,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            play_builtin_sound_async(
                                                &self.paths,
                                                snd,
                                                self.settings.friend_sound_volume,
                                            );
                                        }
                                    },
                                );
                                if (idx + 1) % cols == 0 {
                                    ui.end_row();
                                }
                            }
                        });

                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new(tr(lang, "admin.custom_sounds"))
                            .small()
                            .color(text_secondary()),
                    );
                    ui.add_space(6.0);
                    if ui_button_icon(
                        ui,
                        "admin_add_custom_sound_btn",
                        Some(Icon::Plus),
                        tr(lang, "admin.add_sound_file"),
                        ButtonVariant::Secondary,
                        !self.file_picker_open,
                        28.0,
                    )
                    .clicked()
                    {
                        self.request_file_pick(FilePickPurpose::AdminSoundFile);
                    }

                    if !self.friends_store.custom_sounds.is_empty() {
                        ui.add_space(8.0);
                        let mut remove_custom_idx: Option<usize> = None;
                        for (idx, cs) in self.friends_store.custom_sounds.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.set_max_width(card_w);
                                ui.label(egui::RichText::new(&cs.name).strong());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if ui_icon_button(
                                            ui,
                                            ("custom_snd_rm", idx),
                                            Icon::Trash,
                                            tr(lang, "btn.remove"),
                                            ButtonVariant::Danger,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            remove_custom_idx = Some(idx);
                                        }
                                        if ui_button_icon(
                                            ui,
                                            ("custom_snd_send", idx),
                                            Some(Icon::Volume),
                                            tr(lang, "admin.send"),
                                            ButtonVariant::Primary,
                                            can_send,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            self.friends_service.send(
                                                FriendsCommand::SendCustomSound {
                                                    targets: targets.clone(),
                                                    sound_name: cs.name.clone(),
                                                    path: std::path::PathBuf::from(&cs.path),
                                                },
                                            );
                                            anim::emit_burst(
                                                ctx,
                                                anim::pointer_or_center(ctx),
                                                accent(),
                                                8,
                                            );
                                        }
                                        if ui_icon_button(
                                            ui,
                                            ("custom_snd_prev", idx),
                                            Icon::Play,
                                            "Preview",
                                            ButtonVariant::Subtle,
                                            true,
                                            26.0,
                                        )
                                        .clicked()
                                        {
                                            play_audio_file_async(
                                                std::path::PathBuf::from(&cs.path),
                                                self.settings.friend_sound_volume,
                                            );
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);
                        }
                        if let Some(idx) = remove_custom_idx {
                            self.friends_store.custom_sounds.remove(idx);
                            let _ = save_friends(&self.paths, &self.friends_store);
                        }
                    }
                });
            }

            // 5. Recent Sound Log
            if !self.friend_sound_log.is_empty() {
                ui.add_space(12.0);
                card_frame(false, 0.0).show(ui, |ui| {
                    ui.set_min_width(card_w);
                    ui.set_max_width(card_w);
                    section_header(ui, tr(lang, "friends.sound_log"));
                    ui.add_space(4.0);
                    for entry in self.friend_sound_log.iter().rev() {
                        ui.label(
                            egui::RichText::new(entry)
                                .monospace()
                                .small()
                                .color(text_secondary()),
                        );
                    }
                });
            }
        });
    }
}
