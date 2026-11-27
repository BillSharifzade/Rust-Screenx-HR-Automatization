pub mod config;
pub mod database;
pub mod dto;
pub mod error;
pub mod middleware;
pub mod models;
pub mod routes;
pub mod services;
pub mod utils;

use crate::services::{
    ai_service::AIService, embed_service::EmbedService, eval_service::EvalService,
    notification_service::NotificationService, test_service::TestService,
    vacancy_service::VacancyService, candidate_service::CandidateService,
    koinotinav_service::KoinotinavService, onef_service::OneFService,
    onef_vacancy_service::OneFVacancyService, onef_match_service::OneFMatchService,
    message_service::MessageService,
    interview_form_service::InterviewFormService,
    attempt_service::AttemptService,
    response_service::ResponseService,
};
use crate::utils::login_guard::LoginGuard;
use reqwest::Client;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub login_guard: LoginGuard,
    pub test_service: TestService,
    pub ai_service: AIService,
    pub eval_service: EvalService,
    pub embed_service: EmbedService,
    pub notification_service: NotificationService,
    pub vacancy_service: VacancyService,
    pub candidate_service: CandidateService,
    pub koinotinav_service: KoinotinavService,
    pub onef_service: OneFService,
    pub site_vacancy_sync: crate::services::site_vacancy_service::SiteVacancySync,
    pub onef_vacancy_service: OneFVacancyService,
    pub onef_match_service: OneFMatchService,
    pub message_service: MessageService,
    pub interview_form_service: InterviewFormService,
    pub attempt_service: AttemptService,
    pub response_service: ResponseService,
}

impl AppState {
    pub fn new(pool: PgPool) -> Self {
        let config = crate::config::get_config();
        let http_client = Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap();

        let test_service = TestService::new(pool.clone());
        let ai_service = AIService::new(
            config.openai_api_key.clone(),
            config.openai_base_url.clone(),
            http_client.clone(),
        );
        let eval_service = EvalService::new(config.openai_api_key.clone(), http_client.clone());
        let embed_service = EmbedService::new(config.openai_api_key.clone(), http_client.clone());
        let notification_service =
            NotificationService::new(pool.clone(), config.telegram_bot_webhook_url.clone());
        let vacancy_service = VacancyService::new(pool.clone());
        let candidate_service = CandidateService::new(pool.clone());
        let koinotinav_service = KoinotinavService::new();
        let onef_service = OneFService::new(config.onef_base_urls.clone());
        let site_vacancy_sync = crate::services::site_vacancy_service::SiteVacancySync::new(
            pool.clone(),
            koinotinav_service.clone(),
            onef_service.clone(),
        );
        let onef_vacancy_service =
            OneFVacancyService::new(pool.clone(), config.onef_read_base_url.clone());
        let onef_match_service = OneFMatchService::new(
            pool.clone(),
            ai_service.clone(),
            onef_vacancy_service.clone(),
        );
        let message_service = MessageService::new(pool.clone());
        let interview_form_service = InterviewFormService::new(
            pool.clone(),
            ai_service.clone(),
            http_client,
        );
        let attempt_service = AttemptService::new(pool.clone());
        let response_service = ResponseService::new(pool.clone());

        Self {
            pool,
            login_guard: LoginGuard::default(),
            test_service,
            ai_service,
            eval_service,
            embed_service,
            notification_service,
            vacancy_service,
            candidate_service,
            koinotinav_service,
            onef_service,
            site_vacancy_sync,
            onef_vacancy_service,
            onef_match_service,
            message_service,
            interview_form_service,
            attempt_service,
            response_service,
        }
    }
}
