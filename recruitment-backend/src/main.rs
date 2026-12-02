use axum::{
    extract::DefaultBodyLimit,
    routing::{get, post},
    Router,
};
use recruitment_backend::services::queue_service::AiQueueService;
use recruitment_backend::{
    config::{get_config, init_config},
    database::pool::create_pool,
    routes, AppState,
};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing::info;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    init_config()?;
    let config = get_config();

    let pool = create_pool().await?;
    
    let _ = sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 20260120150000 AND version < 20260120160000")
        .execute(&pool)
        .await;

    sqlx::migrate!("./migrations").run(&pool).await?;

    let app_state = AppState::new(pool);
    app_state.koinotinav_service.spawn_background_refresh();

    {
        let importer = recruitment_backend::services::portal_application_service::PortalApplicationService::new(
            app_state.pool.clone(),
            app_state.koinotinav_service.clone(),
            app_state.onef_service.clone(),
            config.webapp_url.clone(),
        );
        if importer.is_enabled() {
            tokio::spawn(async move {
                loop {
                    match importer.sync().await {
                        Ok(r) if r.imported > 0 || r.failed > 0 => info!(
                            "Job board applications: {} imported, {} failed ({} fetched)",
                            r.imported, r.failed, r.fetched
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("Job board application import failed: {}", e),
                    }
                    // Picks up applications the AI graded since the last pass.
                    match importer.forward_to_onef().await {
                        Ok(r) if r.sent > 0 || r.failed > 0 => info!(
                            "Job board applications to 1F: {} sent, {} failed",
                            r.sent, r.failed
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("Forwarding job board applications to 1F failed: {}", e),
                    }
                    tokio::time::sleep(Duration::from_secs(2 * 60)).await;
                }
            });
        } else {
            tracing::warn!("KOINOTINAV_API_KEY is not set; job board applications are not imported");
        }
    }

    {
        let sync = app_state.site_vacancy_sync.clone();
        if sync.is_enabled() {
            info!(
                "Site vacancies without a 1F number are sent to {}",
                sync.target_url().unwrap_or_default()
            );
            tokio::spawn(async move {
                // Lets the first job board snapshot land before the first pass.
                tokio::time::sleep(Duration::from_secs(30)).await;
                loop {
                    match sync.run().await {
                        Ok(r) if r.created + r.existed + r.linked + r.failed > 0 || r.stopped.is_some() => info!(
                            "Site vacancies to 1F: {} unlinked of {}, {} created, {} existed, {} linked, {} failed{}",
                            r.unlinked,
                            r.checked,
                            r.created,
                            r.existed,
                            r.linked,
                            r.failed,
                            r.stopped.map(|s| format!(" (stopped: {})", s)).unwrap_or_default()
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("Sending site vacancies to 1F failed: {}", e),
                    }
                    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
                }
            });
        } else {
            info!("ONEF_API_KEY is not set; site vacancies are not sent to 1F");
        }
    }

    tokio::spawn(keep_telegram_webhook());

    {
        let state = app_state.clone();
        tokio::spawn(async move {
            let queue = AiQueueService::new(state.pool.clone());
            loop {
                match queue.run_once(&state).await {
                    Ok(true) => {
                    }
                    Ok(false) => {
                        tokio::time::sleep(Duration::from_millis(750)).await;
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "AI queue worker error");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
    }

    {
        let state = app_state.clone();
        tokio::spawn(async move {
            let notif =
                recruitment_backend::services::notification_service::NotificationService::new(
                    state.pool.clone(),
                    recruitment_backend::config::get_config()
                        .telegram_bot_webhook_url
                        .clone(),
                );
            loop {
                match notif.run_once().await {
                    Ok(true) => {}
                    Ok(false) => {
                        tokio::time::sleep(Duration::from_millis(1000)).await;
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "Webhook worker error");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }

    {
        let state = app_state.clone();
        tokio::spawn(async move {
            let attempt_svc = recruitment_backend::services::attempt_service::AttemptService::new(state.pool.clone());
            let notif = recruitment_backend::services::notification_service::NotificationService::new(
                state.pool.clone(),
                recruitment_backend::config::get_config().telegram_bot_webhook_url.clone(),
            );
            loop {
                if let Err(e) = attempt_svc.check_deadlines(&notif).await {
                    tracing::error!("Deadline checker error: {:?}", e);
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }

    {
        // Every submitted attempt: AI scores the open answers, writes the
        // analysis, and the result goes to 1F.
        let state = app_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            loop {
                match recruitment_backend::services::attempt_check_service::run_due(&state).await {
                    Ok(n) if n > 0 => continue,
                    Ok(_) => {}
                    Err(e) => tracing::error!("Attempt check pass failed: {:?}", e),
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    {
        // The AI profile of every candidate's current CV (`ai_profile` for 1F).
        let state = app_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            loop {
                match recruitment_backend::services::ai_profile_service::run_due(&state).await {
                    Ok(n) if n > 0 => continue,
                    Ok(_) => {}
                    Err(e) => tracing::error!("AI profile pass failed: {:?}", e),
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
    }

    {
        let state = app_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            loop {
                if let Err(e) = state.response_service.reconcile_missing().await {
                    tracing::error!("Response reconcile error: {:?}", e);
                }
                match state.response_service.claim_ungraded(3).await {
                    Ok(batch) => {
                        for u in batch {
                            match routes::responses::grade_one(&state, u.candidate_id, u.vacancy_id).await {
                                Ok((grade, comment, title)) => {
                                    if let Err(e) = state
                                        .response_service
                                        .set_ai_result(u.id, grade, comment, title)
                                        .await
                                    {
                                        tracing::error!("Failed to store AI grade for {}: {:?}", u.id, e);
                                    } else {
                                        tracing::info!("AI graded response {} ({}%)", u.id, grade);
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("AI grading failed for response {}: {:?}", u.id, e);
                                    let _ = state
                                        .response_service
                                        .mark_ai_failed(u.id, Some("AI grading unavailable".into()))
                                        .await;
                                }
                            }
                        }
                    }
                    Err(e) => tracing::error!("claim_ungraded error: {:?}", e),
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }

    {
        let state = app_state.clone();
        tokio::spawn(async move {
            if !state.onef_vacancy_service.is_enabled() {
                return;
            }
            let interval = Duration::from_secs(get_config().onef_vacancy_sync_interval_secs);
            loop {
                if let Err(e) = state.onef_vacancy_service.sync().await {
                    tracing::error!("1F vacancy catalogue sync failed: {:?}", e);
                }
                tokio::time::sleep(interval).await;
            }
        });
    }

    let base_routes = Router::new().route("/health", get(routes::health::health));

    let integration_api = Router::new()
        .route(
            "/api/integration/test-invites",
            get(routes::integration::list_test_invites).post(routes::integration::create_test_invite),
        )
        .route(
            "/api/integration/tests",
            get(routes::integration::list_tests).post(routes::integration::create_test),
        )
        .route(
            "/api/integration/tests/:id",
            get(routes::integration::get_test_by_id)
                .patch(routes::integration::update_test)
                .delete(routes::integration::delete_test),
        )


        .route(
            "/api/integration/tests/:id/pdf",
            get(routes::export::export_test_pdf),
        )
        .route(
            "/api/integration/tests/all/pdf",
            get(routes::export::export_all_tests_pdf),
        )
        .route(
            "/api/integration/tests/generate",
            post(routes::integration::generate_test_spec),
        )
        .route(
            "/api/integration/tests/generate-ai",
            post(routes::integration::generate_ai_test),
        )
        .route(
            "/api/onef/vacancies/description",
            post(routes::integration::generate_vacancy_description),
        )
        .route(
            "/api/integration/vacancies",
            get(routes::vacancy::list_vacancies).post(routes::vacancy::create_vacancy),
        )
        .route(
            "/api/integration/external-vacancies",
            get(routes::koinotinav::list_external_vacancies),
        )
        .route(
            "/api/onef/vacancies/external",
            post(routes::external_vacancy::create_external_vacancy),
        )
        .route(
            "/api/onef/vacancies/external/update",
            post(routes::external_vacancy::update_external_vacancy),
        )
        .route(
            "/api/onef/vacancies/external/delete",
            post(routes::external_vacancy::delete_external_vacancy),
        )
        .route(
            "/api/onef/vacancies/external/options",
            get(routes::external_vacancy::external_vacancy_options),
        )
        .route(
            "/api/onef/vacancies/site-sync",
            get(routes::external_vacancy::site_vacancy_sync_status),
        )
        .route(
            "/api/onef/vacancies/site-sync/run",
            post(routes::external_vacancy::run_site_vacancy_sync),
        )
        .route(
            "/api/integration/vacancies/:id",
            get(routes::vacancy::get_vacancy)
                .patch(routes::vacancy::update_vacancy)
                .delete(routes::vacancy::delete_vacancy),
        )
        .route(
            "/api/integration/ai-jobs",
            post(routes::integration::enqueue_ai_job),
        )
        .route(
            "/api/integration/ai-jobs/:id",
            get(routes::integration::get_ai_job),
        )
        .route(
            "/api/integration/test-attempts/:id",
            get(routes::integration::get_test_attempt_by_id)
                .delete(routes::integration::delete_test_invite),
        )
        .route(
            "/api/integration/test-attempts/:id/grade",
            post(routes::integration::grade_presentation),
        )
        .route(
            "/api/integration/test-attempts/:id/grade-answer",
            post(routes::integration::grade_test_answer),
        )
        .route(
            "/api/integration/test-attempts",
            get(routes::integration::list_test_attempts),
        )
        .route(
            "/api/integration/responses",
            get(routes::responses::list_responses),
        )
        .route(
            "/api/integration/responses/:id",
            get(routes::responses::get_response)
                .patch(routes::responses::update_response),
        )
        .route(
            "/api/integration/candidates",
            get(routes::integration::list_candidates),
        )
        .route(
            "/api/integration/candidates/:id",
            axum::routing::delete(routes::candidate_routes::delete_candidate),
        )
        .route(
            "/api/integration/candidates/:id/status",
            post(routes::candidate_routes::update_candidate_status),
        )
        .route(
            "/api/integration/analyze-suitability/:id",
            post(routes::candidate_routes::analyze_candidate_suitability),
        )
        .route(
            "/api/integration/candidates/:id/onef-grade",
            post(routes::candidate_routes::share_candidate_grade_to_onef),
        )
        .route(
            "/api/integration/tests/all",
            get(routes::integration::list_all_tests),
        )
        .route(
            "/api/integration/candidates/statuses",
            get(routes::integration::sync_candidate_statuses),
        )
        .route(
            "/api/integration/test-attempts/needs-review",
            get(routes::integration::list_attempts_for_review),
        )
        .route(
            "/api/integration/messages",
            post(routes::integration::send_message),
        )
        .route(
            "/api/integration/messages/:candidate_id",
            get(routes::integration::get_chat_messages),
        )
        .route(
            "/api/integration/messages/unread",
            get(routes::integration::get_unread_count),
        )

        .route(
            "/api/integration/notifications/poll",
            get(routes::integration::poll_notifications),
        )
        .route(
            "/api/integration/dashboard/stats",
            get(routes::integration::get_dashboard_stats),
        )
        .route(
            "/api/integration/candidates/:id/export",
            get(routes::export::export_candidate),
        )
        .route(
            "/api/integration/candidates/export",
            post(routes::export::export_candidates_bulk),
        )

        .layer(axum::middleware::from_fn_with_state(
            recruitment_backend::middleware::rate_limit::new_rps_state(config.integration_rps),
            recruitment_backend::middleware::rate_limit::rps_middleware,
        ));

    let public_api = Router::new()
        .route(
            "/api/public/tests/:token",
            get(routes::public::get_test_by_token),
        )
        .route(
            "/api/public/tests/:token/start",
            post(routes::public::start_test),
        )
        .route(
            "/api/public/tests/:token/answer",
            axum::routing::patch(routes::public::save_answer),
        )
        .route(
            "/api/public/tests/:token/submit",
            post(routes::public::submit_test),
        )
        .route(
            "/api/public/tests/:token/submit-presentation",
            post(routes::public::submit_presentation),
        )
        .route(
            "/api/public/tests/:token/status",
            get(routes::public::get_status),
        )
        .route(
            "/api/public/tests/:token/heartbeat",
            post(routes::public::heartbeat),
        )
        .route(
            "/api/public/tests/:token/report-violation",
            post(routes::public::report_violation),
        )
        .route(
            "/api/public/vacancies",
            get(routes::vacancy::list_public_vacancies),
        )
        .route(
            "/api/public/vacancies/:id",
            get(routes::vacancy::get_public_vacancy),
        )
        .route(
            "/api/webhook/telegram",
            post(routes::telegram::handle_webhook),
        )
        .route(
            "/api/candidate/register",
            post(routes::candidate_routes::register_candidate),
        )
        .route(
            "/api/candidate/:id",
            get(routes::candidate_routes::get_candidate),
        )
        .route(
            "/api/candidate/:id/cv",
            axum::routing::patch(routes::candidate_routes::update_candidate_cv),
        )
        .route(
            "/api/candidate/apply",
            post(routes::candidate_routes::apply_for_vacancy),
        )
        .route(
            "/api/candidate/:id/applications",
            get(routes::candidate_routes::get_candidate_applications),
        )
        .route(
            "/api/vacancy/:id/candidates",
            get(routes::candidate_routes::get_candidates_for_vacancy),
        )
        .route(
            "/api/candidate/:id/history",
            get(routes::candidate_routes::get_candidate_history),
        )
        .route(
            "/api/external-vacancies",
            get(routes::koinotinav::list_external_vacancies),
        )
        .layer(axum::middleware::from_fn_with_state(
            recruitment_backend::middleware::rate_limit::new_rps_state(config.public_rps),
            recruitment_backend::middleware::rate_limit::rps_middleware,
        ));

    let onef_api = Router::new()
        .route(
            "/api/onef/messages",
            post(routes::onef::send_message),
        )
        .route(
            "/api/onef/messages/:candidate_id",
            get(routes::onef::get_chat_history),
        )
        .route(
            "/api/onef/messages/unread",
            get(routes::onef::get_unread_count),
        )
        .route(
            "/api/onef/dashboard",
            get(routes::onef::get_dashboard_stats),
        )
        .route(
            "/api/onef/vacancies",
            get(routes::onef::list_vacancies),
        )
        .route(
            "/api/onef/vacancies/:id",
            get(routes::onef::get_vacancy),
        )
        .route(
            "/api/onef/candidates",
            get(routes::onef::list_candidates).post(routes::onef_candidates::create_candidate),
        )
        .route(
            "/api/onef/candidates/:id",
            get(routes::onef_candidates::get_candidate),
        )
        .route(
            "/api/onef/candidates/:id/attempts",
            get(routes::onef::get_candidate_attempts),
        )
        .route(
            "/api/onef/candidates/:id/cvs",
            get(routes::onef::list_candidate_cvs),
        )
        .route(
            "/api/onef/attempts_filter",
            get(routes::onef::list_attempts_filter),
        )
        .route(
            "/api/onef/attempts",
            get(routes::onef::list_all_attempts),
        )
        .route(
            "/api/onef/attempts/:id",
            get(routes::onef::get_test_attempt),
        )
        .route(
            "/api/onef/attempts/external",
            post(routes::onef_tests::create_external_attempt),
        )
        .route(
            "/api/onef/candidates/:id/status",
            post(routes::onef::update_candidate_status),
        )
        .route(
            "/api/onef/candidates/:id/analyze",
            post(routes::candidate_routes::analyze_candidate_suitability),
        )
        .route(
            "/api/onef/pipeline/advise",
            post(routes::onef::pipeline_advise),
        )
        .route(
            "/api/onef/tests",
            get(routes::onef::list_tests),
        )
        .route(
            "/api/onef/tests/import",
            post(routes::onef_tests::import_test),
        )
        .route(
            "/api/onef/tests/:id",
            get(routes::onef_tests::get_test),
        )
        .route(
            "/api/onef/tests/:id/pdf",
            get(routes::onef_tests::get_test_pdf),
        )
        .route(
            "/api/onef/invites",
            post(routes::onef::create_test_invite),
        )
        .route(
            "/api/onef/dictionaries/candidate-statuses",
            get(routes::onef::list_candidate_statuses),
        )
        .route(
            "/api/onef/dictionaries/test-statuses",
            get(routes::onef::list_test_statuses),
        )
        .route(
            "/api/onef/matching/vacancies",
            get(routes::onef_vacancies::list_onef_vacancies),
        )
        .route(
            "/api/onef/matching/vacancies/:vacancy_id_1f",
            get(routes::onef_vacancies::get_onef_vacancy),
        )
        .route(
            "/api/onef/matching/sync",
            post(routes::onef_vacancies::sync_onef_vacancies),
        )
        .route(
            "/api/onef/matching/candidate",
            post(routes::onef_vacancies::match_candidate),
        )
        .route(
            "/api/onef/matching/vacancy",
            post(routes::onef_candidates::match_vacancy),
        )
        .route(
            "/api/onef/interview-forms/recognize",
            post(routes::interview_forms::recognize),
        )
        .route(
            "/api/onef/interview-forms/jobs/:job_id",
            get(routes::interview_forms::get_job),
        )
        .route(
            "/api/onef/interview-forms/results/:id",
            get(routes::interview_forms::get_result),
        )
        .route(
            "/api/onef/interview-forms/results/:id/pdf",
            get(routes::interview_forms::get_result_pdf),
        )
        .route(
            "/api/onef/interview-forms/results/:id/review",
            post(routes::interview_forms::submit_review),
        )
        .route(
            "/api/onef/interview-forms/review-queue",
            get(routes::interview_forms::review_queue),
        )
        .route(
            "/api/onef/interview-forms/schema",
            get(routes::interview_forms::schema),
        )
        .layer(axum::middleware::from_fn_with_state(
            recruitment_backend::middleware::rate_limit::new_rps_state(config.integration_rps),
            recruitment_backend::middleware::rate_limit::rps_middleware,
        ));


    let auth_public = Router::new()
        .route("/api/auth/login", post(routes::auth::login))
        .layer(axum::middleware::from_fn_with_state(
            recruitment_backend::middleware::rate_limit::new_rps_state(config.public_rps),
            recruitment_backend::middleware::rate_limit::rps_middleware,
        ));

    let auth_session = Router::new()
        .route("/api/auth/me", get(routes::auth::me))
        .route(
            "/api/auth/change-password",
            post(routes::auth::change_my_password),
        )
        .route_layer(axum::middleware::from_fn(
            recruitment_backend::middleware::auth::require_bearer_auth,
        ));

    let auth_admin = Router::new()
        .route(
            "/api/auth/users",
            get(routes::auth::list_users).post(routes::auth::create_user),
        )
        .route(
            "/api/auth/users/:id",
            axum::routing::patch(routes::auth::update_user).delete(routes::auth::delete_user),
        )
        .route(
            "/api/auth/users/:id/password",
            post(routes::auth::reset_password),
        )
        .route_layer(axum::middleware::from_fn(
            recruitment_backend::middleware::auth::require_admin,
        ));

    let upload_path = std::env::var("UPLOADS_DIR").unwrap_or_else(|_| "/app/uploads".to_string());
    info!("Serving uploads from: {}", upload_path);

    if recruitment_backend::middleware::onef_key::configured_key().is_none() {
        tracing::warn!("ONEF_API_KEY is not set; every /api/onef/* call is refused with 401");
    }

    let app = base_routes
        .merge(integration_api)
        .merge(public_api)
        .merge(onef_api)
        .merge(auth_public)
        .merge(auth_session)
        .merge(auth_admin)
        .nest_service("/uploads", tower_http::services::ServeDir::new(upload_path))
        .with_state(app_state)
        // Every /api/onef/* method, present and future, needs 1F's key.
        .layer(axum::middleware::from_fn(
            recruitment_backend::middleware::onef_key::require_onef_key,
        ))
        .layer(CorsLayer::permissive())
        // Each request's log lines carry its method and path (never the query,
        // which may hold tokens), so an error says which call it came from.
        .layer(TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<axum::body::Body>| {
            tracing::info_span!("request", method = %req.method(), path = %req.uri().path())
        }))
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024));

    let addr: SocketAddr = config.server_address.parse()?;
    info!("Server listening on {}", addr);
    let listener = TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;

    Ok(())
}

/// Keeps the bot's webhook on this server. Another deployment that still holds
/// the bot token (hrb.kit.tj) points the webhook at itself from time to time,
/// and while it does, every message to the bot goes there instead. So the
/// webhook is checked every minute (`TELEGRAM_WEBHOOK_CHECK_SECS`, at least
/// 15) and taken back at once; updates Telegram could not deliver meanwhile
/// are kept and arrive here. The token never reaches the logs.
async fn keep_telegram_webhook() {
    let config = get_config();
    let token = config.telegram_bot_token.trim().to_string();
    let base = config.webapp_url.trim().trim_end_matches('/').to_string();
    if token.is_empty() || base.is_empty() {
        tracing::warn!("Telegram bot token or webapp URL is missing, skipping webhook registration");
        return;
    }
    let target = format!("{}/api/webhook/telegram", base);
    let every = std::env::var("TELEGRAM_WEBHOOK_CHECK_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s >= 15)
        .unwrap_or(60);
    // A fresh connection per check: Telegram drops idle ones, and reusing a
    // dropped one failed about one check in twelve.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(0)
        .build()
        .unwrap_or_default();
    let api = format!("https://api.telegram.org/bot{}", token);
    let mut taken_back: u64 = 0;
    info!("Keeping the Telegram webhook on {} (checked every {}s)", target, every);
    loop {
        let current = match client.get(format!("{}/getWebhookInfo", api)).send().await {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(info) if info["ok"].as_bool() == Some(true) => {
                    Some(info["result"]["url"].as_str().unwrap_or("").to_string())
                }
                Ok(info) => {
                    tracing::warn!(
                        "Telegram getWebhookInfo refused: {}",
                        info["description"].as_str().unwrap_or("no description")
                    );
                    None
                }
                Err(e) => {
                    tracing::warn!("Telegram getWebhookInfo unreadable: {}", e.without_url());
                    None
                }
            },
            Err(e) => {
                tracing::warn!("Could not check the Telegram webhook: {}", e.without_url());
                None
            }
        };
        if let Some(current) = current.filter(|c| *c != target) {
            match client
                .post(format!("{}/setWebhook", api))
                .json(&serde_json::json!({ "url": target }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    if current.is_empty() {
                        info!("Telegram webhook set to {}", target);
                    } else {
                        taken_back += 1;
                        tracing::warn!(
                            "Telegram webhook had been moved to '{}'; set back to {} ({} time(s) since start)",
                            current,
                            target,
                            taken_back
                        );
                    }
                }
                Ok(r) => tracing::warn!("Telegram setWebhook answered {}", r.status()),
                Err(e) => tracing::warn!("Telegram setWebhook failed: {}", e.without_url()),
            }
        }
        tokio::time::sleep(Duration::from_secs(every)).await;
    }
}
