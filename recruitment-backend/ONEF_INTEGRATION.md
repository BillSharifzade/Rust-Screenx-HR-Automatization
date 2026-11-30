# 1F Integration Documentation

**Version:** 1.4  
**Last Updated:** 2026-11-30  
**Target Audience:** 1F Developers / Integrators

---

## 1. Overview
The OneF (1F) integration allows for real-time synchronization of recruitment data, candidate communication via Telegram, and management of technical assessments.

All dedicated OneF endpoints are hosted at: `https://your-recruitment-domain.com/api/onef/`

### Authentication
Every `/api/onef/*` method needs the header `X-OneF-Key`: the same key 1F uses for its own `siteVacancy` action (platform env `ONEF_API_KEY`; `ONEF_INBOUND_KEY` overrides it for this direction). Without it, or with a wrong one, the answer is `401`. With no key configured on the platform every call is refused.

Errors are `{"detail": "<Russian sentence>", "error": "<same>"}` with a matching status (400, 401, 404, 409, 5xx). Requests are also rate limited to `INTEGRATION_RPS` (default 10 per second).

---

## 2. Webhooks (Real-Time Push)

Enable real-time updates by configuring the `ONEF_WEBHOOK_URL` environment variable. All webhooks are sent as `POST` requests with a standard JSON wrapper.

### Standard Request Wrapper
```json
{
  "requestBody": {
    "event_type": "string",
    ...
  }
}
```

### 2.1 New Application (`new_application`)
Triggered when a candidate applies for a vacancy (internal or external).
```json
{
  "requestBody": {
    "event_type": "new_application",
    "vacancy_id": 123,
    "vacancy_name": "Senior Rust Developer",
    "applied_at": "2026-02-11T12:00:00Z",
    "source": 1,
    "candidate": {
      "id": "uuid",
      "telegram_id": 123456789,
      "fullname": "John Doe",
      "name": "John",
      "surname": "Doe",
      "email": "john@example.com",
      "phone": "+123456789",
      "dob": "1990-01-01",
      "cv_url": "https://recruit.work/uploads/cv_123.pdf",
      "ai_rating": 85,
      "ai_comment": "Strong match based on experience."
    }
  }
}
```

`source` says where the candidate applied, as an ID:

| `source` | Where |
|---|---|
| `1` | Telegram bot |
| `2` | job.koinotinav.tj |

New sources get the next number; an existing number never changes meaning. 1F should treat an unknown number as "other" rather than reject the event.

`candidate.cv_url` is the candidate's current CV: the one they uploaded last, through the bot or with any application on the site. Earlier CVs are kept as versions (`GET /candidates/{id}/cvs`). A site application without a file is sent with the current CV. A repeat application to the same vacancy that brings a new CV is graded again on it, so `ai_rating` and `ai_comment` describe the CV sent.

`candidate.city` is the city the candidate gave. The bot's registration form asks for it, and bot candidates who registered before 2026-11-26 are asked once on their next application. It is left out when the candidate gave none.

Applications left on job.koinotinav.tj come as the same event once the AI has graded them, with these differences:
- `source` is `2`.
- `candidate.telegram_id` is `null` unless the applicant also used the bot.
- `candidate.city` and `candidate.about` come from that application's site form. They are left out when the form field was empty.
- `vacancy_id` is the job site vacancy number, whether or not 1F has linked it (`ExternalVacancyId`). It is `0` for a general application not tied to a vacancy.

Each application is sent once. If no 1F server accepts it (non-2xx, or `"success": false`), it is retried every 15 minutes, up to 12 times.

### 2.2 New Message (`new_message`)
Triggered when a candidate sends a message via the Telegram bot.
```json
{
  "requestBody": {
    "event_type": "new_message",
    "candidate_id": "uuid",
    "telegram_id": 123456789,
    "text": "Hello, I have a question about the test.",
    "received_at": "2026-02-11T12:05:00Z"
  }
}
```

### 2.3 Candidate Status Changed (`candidate_status_changed`)
Triggered when an HR manager updates a candidate's status.
```json
{
  "requestBody": {
    "event_type": "candidate_status_changed",
    "candidate_id": "uuid",
    "status": "reviewing",
    "updated_at": "2026-02-11T12:10:00Z"
  }
}
```

### 2.4 Test Status Changed (`test_status_changed`)
Sent for every attempt (Telegram, office, paper) to `postTestStatus`: when it starts (`in_progress`, no score), once it has been checked, and again when HR finishes reviewing an answer the AI could not score. Besides the fields below, each event carries `event`, `attempt_id`, `external_attempt_id` (null for Telegram), `hiring_task_id_1f`, `vacancy_id_1f`, `test_external_id`, `test_version`, `channel`, `status`, `score`, `max_score`, `percent`, `passed`, `analysis` (the AI's 3–5 sentence conclusion) and `questions` (`[{name, correct, points, max_points}]`). See §3.9 and `OneFTestResultEvent` in the Swagger file.

The older shape, still sent alongside:
```json
{
  "requestBody": {
    "event_type": "test_status_changed",
    "attempt_id": "uuid",
    "candidate_id": "uuid",
    "test_id": "uuid",
    "status": "in_progress", 
    "score": 85.0,
    "max_score": 100.0,
    "percentage": 85.0,
    "passed": true,
    "updated_at": "2026-02-11T12:15:00Z"
  }
}
```
*Note: `score`, `max_score`, `percentage`, and `passed` are only present when the status is `completed`, `passed`, or `failed`.*

### 2.5 Grade Shared (`grade_shared`)
Triggered when a grade is manually shared with OneF.
```json
{
  "requestBody": {
    "event_type": "grade_shared",
    "candidate_id": "uuid",
    "grade": 90,
    "shared_at": "2026-02-11T12:20:00Z"
  }
}
```

---

### 2.6 Vacancy Created On The Job Site (`siteVacancy`)
Vacancies are meant to be created in 1F, which publishes them with its number as `external_id`. One created directly in the job site admin has no 1F number, so the platform sends it to 1F, which opens a draft that HR completes.

- `POST {1F}/action/siteVacancy`, header `X-OneF-Key: <key from 1F>` (platform env `ONEF_API_KEY`). The URL is `ONEF_SITE_VACANCY_URL`, or the first `ONEF_BASE_URLS` entry plus `/action/siteVacancy`. The body is sent bare, not wrapped in `requestBody`.
- Sent once for every published site vacancy without a 1F number, the ones that existed before included. A pass runs every 5 minutes; `POST /api/onef/vacancies/site-sync/run` runs one now.
- 1F always answers HTTP 200: `{"status": "created" | "exists", "onef_task_id": N}` or `{"status": "error", "error": "..."}`.
- On `created` or `exists` the platform writes `onef_task_id` to the site vacancy as its `external_id`. The vacancy then counts as linked and is not sent again.
- On `error` it is retried every 30 minutes, up to 48 times. A refused key (`unauthorized`) stops the pass and is not counted against the vacancy.
- `created_by_email` is `null`: the job site API does not say who created a vacancy yet.
- `GET /api/onef/vacancies/site-sync` lists what was sent and what came back.

```json
{
  "site_vacancy_id": 104,
  "title": "Бухгалтер",
  "content": "<p>…</p>",
  "company": "КОИНОТИ НАВ",
  "direction": "Финансы и бухгалтерия",
  "city": "Душанбе",
  "url": "https://job.koinotinav.tj/vacancies/104",
  "created_at": "2026-11-27T09:15:00Z",
  "created_by_email": null
}
```

## 3. V2: Dedicated OneF API Endpoints

### 3.1 Dashboard Stats
*   **Endpoint:** `GET /dashboard`
*   **Description:** Retrieves high-level recruitment metrics.
*   **Response:**
```json
{
  "candidates_total": 1500,
  "candidates_new_today": 12,
  "active_vacancies": 45,
  "test_attempts_pending": 82,
  "recruitment_funnel": {
    "registered": 1500,
    "applied": 1420,
    "test_started": 800,
    "test_completed": 650,
    "hired": 52
  }
}
```

### 3.2 Candidate Management

#### List Candidates
*   **Endpoint:** `GET /candidates`
*   **Description:** Retrieves a list of all candidates.
*   **Response:** Array of Candidate objects.

#### Get Candidate Details
*   **Endpoint:** `GET /candidates/{id}`
*   **Description:** Retrieves full profile information for a specific candidate.

#### CV History
*   **Endpoint:** `GET /candidates/{id}/cvs`
*   **Description:** Every CV the candidate uploaded, newest first. The first is current: the one sent as `cv_url`. `source` is `telegram`, `job_site` (with `application_id`, the site application it came with) or `before_history` (the CV the candidate had when versions started being kept on 2026-11-28).
*   **Response:**
```json
{
  "candidate_id": "uuid",
  "count": 2,
  "items": [
    {
      "version": 2,
      "current": true,
      "cv_url": "https://dchr.koinotinav.com/uploads/cv/5f7275ed-....pdf",
      "file_name": "CV 2026.pdf",
      "source": "job_site",
      "application_id": 58,
      "uploaded_at": "2026-11-28T09:12:40Z"
    },
    {
      "version": 1,
      "current": false,
      "cv_url": "https://dchr.koinotinav.com/uploads/cv/d92776fa-....pdf",
      "file_name": null,
      "source": "before_history",
      "application_id": null,
      "uploaded_at": "2026-11-23T12:07:42Z"
    }
  ]
}
```

#### Update Candidate Status
*   **Endpoint:** `POST /candidates/{id}/status`
*   **Payload:** `{ "status": "reviewing" }`
*   **Response:** `{ "id": "uuid", "status": "reviewing", "updated_at": "..." }`

#### Trigger AI Analysis
*   **Endpoint:** `POST /candidates/{id}/analyze`
*   **Description:** Manually triggers a new AI suitability analysis.
*   **Response:** Updated Candidate object.

---

### 3.3 Chat & Communication

#### Get Chat History
*   **Endpoint:** `GET /messages/{candidate_id}`
*   **Description:** Returns all messages for a candidate. Automatically marks inbound messages as read.
*   **Response:**
```json
[
  {
    "id": "uuid",
    "direction": "inbound",
    "text": "Hello!",
    "created_at": "...",
    "is_read": true
  }
]
```

#### Send Message
*   **Endpoint:** `POST /messages`
*   **Description:** Sends a message to the candidate via Telegram.
*   **Payload:**
```json
{
  "candidate_id": "uuid",
  "text": "Your interview is scheduled for tomorrow."
}
```

#### Global Unread Count
*   **Endpoint:** `GET /messages/unread`
*   **Response:** `{ "unread_count": 5 }`

---

### 3.4 Tests & Invitations

#### List Active Tests
*   **Endpoint:** `GET /tests`
*   **Description:** Lists all tests available for assignment.

#### Create Test Invitation
*   **Endpoint:** `POST /invites`
*   **Payload:**
```json
{
  "candidate_id": "uuid",
  "test_id": "uuid"
}
```
*   **Response:** Details of the created invitation, including the `test_url`.

#### Filter Test Attempts
*   **Endpoint:** `GET /attempts_filter`
*   **Query Parameters:** `status`, `email`, `page`, `limit`
*   **Description:** Filterable list of all test attempts with pagination payload.

#### List All Attempts
*   **Endpoint:** `GET /attempts`
*   **Description:** Simple robust query without complex query params, directly emits all test attempts.

#### Get Candidate Attempts
*   **Endpoint:** `GET /candidates/{id}/attempts`
*   **Description:** Lists all test attempts for a specific candidate.

#### Get Detailed Attempt Result
*   **Endpoint:** `GET /attempts/{id}`
*   **Description:** Retrieves full results for a specific attempt, including answers.

---

### 3.5 Vacancies

#### List Vacancies
*   **Endpoint:** `GET /vacancies`
*   **Description:** Lists all published vacancies.

#### Get Vacancy Details
*   **Endpoint:** `GET /vacancies/{id}`

---

### 3.6 Dictionaries

#### Candidate Statuses
*   **Endpoint:** `GET /dictionaries/candidate-statuses`
*   **Response:** `[{ "id": "new", "label": "New" }, ...]`

#### Test Statuses
*   **Endpoint:** `GET /dictionaries/test-statuses`
*   **Response:** `[{ "id": "pending", "label": "Pending (Invite Sent)" }, ...]`

---

### 3.7 AI Vacancy Matching

Ranks the whole 1F vacancy catalogue for one candidate. Self-contained: it keeps its own
synced copy of 1F's vacancies and does not touch the platform's `/vacancies` records or
the application pipeline.

**Where the data comes from.** The platform pulls vacancies from
`GET http://192.168.1.47/app/v1.2/api/publications/action/getVacancies` on a timer
(only that host serves it — the others return 404). Candidate data is read from the
platform's own database; nothing about the candidate comes from 1F.

#### Rank Vacancies For A Candidate
*   **Endpoint:** `POST /matching/candidate`
*   **Payload:** `{ "candidate_id": "uuid", "top_n": 5 }` — bare or wrapped in `requestBody`.
*   **`candidate_id` is the platform UUID 1F already has**: the `candidate.id` from
    `new_application`, and the `candidate_id` in every later webhook.
*   Cold calls run two AI requests and take 5-15 seconds — **use a timeout of 60s or more**.
    Repeat calls are cached and instant.

```json
{
  "candidate_id": "a109320e-...",
  "candidate_name": "Собиров Суннатулло",
  "scoreable": true,
  "cached": false,
  "catalogue_size": 5,
  "cv_chars": 0,
  "profile": { "education_level": "Высшее", "total_experience_years": 7.0, "...": "..." },
  "matches": [
    {
      "vacancy_id_1f": 29502,
      "external_vacancy_id": "205",
      "name": "Проектный менеджер",
      "company": "BYD",
      "score": 80,
      "rank": 1,
      "breakdown": { "education": 90, "experience": 85, "specialty": 80, "...": 0 },
      "matched": ["Высшее образование", "Опыт 3–5 лет"],
      "missing": ["Таджикский язык"],
      "unknown": ["computer_skills"],
      "comment": "Сильное соответствие по специальности и опыту.",
      "flags": {
        "age_requirement": "от 20 до 30 лет",
        "age_mismatch": false,
        "gender_requirement": "Мужской",
        "data_quality": 60,
        "low_data_quality": true,
        "low_confidence": false
      }
    }
  ]
}
```

**Four things to handle on the 1F side:**

1. **Check `scoreable` before reading scores.** When a CV yields no professional
   information the platform returns `scoreable: false`, a Russian `reason`, and an empty
   `matches` array — rather than inventing numbers from nothing.
2. **Age and gender never affect the score.** They appear in `flags` only, for a human to
   weigh. `age_mismatch` is computed from the candidate's date of birth; it is absent when
   the vacancy states no age requirement or no date of birth is on file. Gender is echoed
   from the vacancy and never compared, because the platform stores no candidate gender.
3. **`unknown` lists dimensions scored 50 for lack of data**, so a neutral 50 can be told
   apart from a genuinely mediocre 50.
4. **`low_data_quality`** means that vacancy's requirement text was placeholder or junk
   when synced. Treat its score with caution.

`cv_chars: 0` does not mean the CV was empty — image CVs and unreadable PDFs are processed
with Vision instead, and still produce a full profile.

#### Catalogue Inspection
*   `GET /matching/vacancies` — the synced catalogue plus `last_synced_at`. Add
    `?include_inactive=true` to include vacancies 1F has withdrawn (kept, not deleted).
*   `GET /matching/vacancies/{vacancy_id_1f}` — one vacancy, by 1F's internal id.
*   `POST /matching/sync` — force a refresh instead of waiting for the timer. Use after
    publishing or editing a vacancy in 1F. Returns counts of what changed. An empty
    response from 1F is treated as a fault and leaves the catalogue untouched.

## 3.9 Tests Written in 1F

Since 2026-11-30 tests are authored in 1F's survey editor (SurveyJS) and imported here.

| Method | What it does |
|---|---|
| `POST /tests/import` | Stores a test, or a newer version of it. Key: `external_id`. Same version again → `200`, nothing changes; higher → new questions for new invitations; lower → `409`. |
| `GET /tests/{id}` | The test (`id` = HRM `test_id` or the 1F `external_id`). `?format=surveyjs` returns the import shape with right answers and points, also for HRM's own tests. |
| `GET /tests/{id}/pdf` | Paper version: questions and options, no answers, lines for name and date. |
| `POST /attempts/external` | Answers from the office or paper, by question `name`. Key: `external_attempt_id`. `202 {"attempt_id", "status": "checking"}`. |
| `POST /invites` | As before, plus optional `vacancy_id_1f` and `hiring_task_id_1f`, echoed in `postTestStatus`. |

**Question types.**
- Supported: `radiogroup`, `checkbox`, `dropdown`, `boolean`, `rating`, `text`, `comment`. Panels are flattened.
- Any other type is refused with `400`, naming the question.
- `correctAnswer` is the right answer and `score` the points (1 if absent).
- A choice question without `correctAnswer` is a survey item worth 0.
- A `checkbox` question counts only when exactly the right options are ticked.
- `text` with a `correctAnswer` is compared as text, ignoring case and spaces.
- `text` and `comment` questions without a `correctAnswer` are scored by the AI.
- A question is required unless it has `isRequired: false`.

**Versions.** Every version is kept. An attempt is checked against the version it was taken on: the snapshot taken when the candidate was invited, or `test_version` in `/attempts/external`. In the HRM admin panel an imported test is read-only: editing or deleting it answers `409`.

**The check.** It runs in the background, usually within a minute:
1. Choice questions are scored.
2. The AI scores open answers from 0 to the question's points. An open answer counts as `correct` at half its points or more.
3. The AI writes the analysis.
4. The result goes to 1F as `postTestStatus`.

If the AI is unavailable, the check is tried 3 times. After that the attempt is sent without `analysis` and with `status: needs_review`. When HR then grades the open answer, the final result is sent again.

The candidate's test page no longer receives right answers.

## 3.10 Candidates Entered in 1F and the AI Profile

`POST /candidates` takes `multipart/form-data` with these fields:
- `external_id`, `full_name`, `email`, `phone` and `source` (3) are required;
- `birth_date` is optional;
- `file` is the CV.

A candidate already known by `external_id`, e-mail or phone is returned (`200`, `created: false`), and their CV is replaced if a file was sent. Phone numbers are compared by digits only. A new candidate is `201`. The reply is `{"candidate_id", "created", "analysis": "queued" | "ready" | "no_resume" | "failed"}`.

`GET /candidates/{id}` now also returns:
- `external_id` (the 1F card number);
- `source`: 1 for the bot, 2 for the site, 3 for 1F;
- `dob`, `city`, `cv_full_url`;
- `ai_profile`, the AI's reading of the current CV.

`ai_profile` holds:
- `status`: `ready`, `processing`, `failed` or `no_resume`;
- `main_field`, `total_experience_months` and `summary`;
- `experience`: one entry per job, each `{company, position, start "YYYY-MM", end (null = works there now), months, duties}`;
- `certificates`;
- preliminary `education`, `languages` and `skills`.

A background job reads every CV and reads it again when a newer one arrives. Months are counted from the dates, with overlapping jobs counted once. Nothing absent from the CV is filled in.

## 3.11 Best Candidates for a 1F Vacancy

`POST /matching/vacancy` takes `{"vacancy_id_1f": "150123", "top_n": 5, "scope": "all" | "applicants", "force": false}`.
- **Finding the vacancy:** by its 1F number, in 1F's catalogue first, otherwise on the job site by `external_id`.
- **Pool:** candidates with a ready `ai_profile`. `accepted`, `rejected` and `blacklisted` candidates are never offered. `applicants` limits the pool to those who applied to the vacancy.
- **Reply:** `candidates: [{candidate_id, external_id, full_name, score, reasons}]`, best first, plus `pool_size` and `without_profile`.
- **Speed:** the ranking is cached until the vacancy or the pool changes. A cold call may take up to 60 s.

## 3.12 Vacancy Card

`GET /vacancies/{id}` reads the job site live:
- `company` is the company name, and `direction` the category;
- `status` is the real one (`published`, `closed`, `draft`), so a vacancy taken off the site shows `closed` at once;
- `external_id`, `url`, `company_id` and `category_id` are also returned.

## 3.7 Interview Form Recognition (Handwritten Sheets)

HR fills in the interview evaluation sheets by hand and photographs them. 1F sends us the
link; we straighten the page, transcribe it with a vision model, score how legible each
field was, and store the result against the candidate.

Two paper templates are in circulation, matching the `interview_1` / `interview_2`
pipeline stages:

| `form_type` | Printed title |
| --- | --- |
| `interview_1` | Форма оценки соискателя в ходе проведения 1-го личного собеседования |
| `interview_2` | Форма оценки соискателя в ходе проведения 2-го личного собеседования |

`GET /api/onef/interview-forms/schema` returns this contract at runtime — the canonical
parameter keys, the critical fields, and the confidence thresholds — so 1F does not have
to keep a copy of it in sync by hand.

### Submit a form

`POST /api/onef/interview-forms/recognize`

Recognition takes tens of seconds, so this queues the work and answers `202` immediately.

```json
{
  "image_url": "https://files.example/scan.jpg",
  "image_urls": ["https://files.example/page1.jpg"],
  "candidate_id": "0f1e...",
  "vacancy_id": 1042,
  "form_type": "interview_1",
  "callback_url": "https://1f.example/hooks/interview-form",
  "external_ref": "1F-DOC-8871"
}
```

Only one of `image_url` / `image_urls` is required; everything else is optional.
`image_urls` wins when both are given, and duplicate links are collapsed. At most 10
images per request, 25 MB each, `http`/`https` only.

`form_type` is a *hint*. The printed page title always wins, and a disagreement is
recorded in `warnings` rather than being silently accepted.

Response:

```json
{
  "job_id": "02b0080f-...",
  "status": "pending",
  "images": 2,
  "callback_status": "pending",
  "poll_url": "/api/onef/interview-forms/jobs/02b0080f-..."
}
```

### Collect the result

Either poll `GET /api/onef/interview-forms/jobs/{job_id}` until `status` leaves
`pending`/`processing`, or supply `callback_url` and we POST the same body to it.

Job `status`: `pending` → `processing` → `completed` | `partial` | `failed`.
`partial` means some pages were read and others were not; `error` lists what failed, per
URL. Each page is processed independently, so one bad link does not lose the rest.

The callback is retried up to 3 times with backoff; `callback_status` tracks
`skipped` / `pending` / `delivered` / `failed`. `external_ref` is echoed back untouched.

```json
{
  "id": "02b0080f-...",
  "status": "completed",
  "external_ref": "1F-DOC-8871",
  "forms": [
    {
      "id": "7bc02f7c-...",
      "form_type": "interview_1",
      "source_url": "https://files.example/scan.jpg",
      "fields": { "...": "see below" },
      "field_confidence": { "candidate_name": 0.94, "interview_date": 0.55 },
      "overall_confidence": 0.81,
      "needs_review": true,
      "low_confidence_fields": ["interview_date"],
      "warnings": ["Glare across the comments block"]
    }
  ]
}
```

### The `fields` object

Header, for both templates: `interviewers` (array — the line often holds two names),
`interview_date` (ISO `YYYY-MM-DD`), `candidate_name`, `candidate_age`,
`position_discussed`, `scheduled_start_time`, `actual_arrival_time`, `interview_from`,
`interview_to` (all times `HH:MM`). `interview_2` adds `interviewer_position`,
`department` and `division`.

`parameters` is an ordered array of `{key, label, value}`:

* On **`interview_1`** the labels are pre-printed, so `key` carries a canonical slug —
  `vacancy_source`, `company_knowledge`, `residence_birthplace`, `family`, `core_values`,
  `goals`, `relatives_in_group`, `salary_expectation`, `self_work_deadline`,
  `planned_start_date`, `ready_to_work_abroad`. Two revisions of this template are in
  circulation and their rows differ, so only the rows actually printed on that sheet
  come back.
* On **`interview_2`** the labels are handwritten and differ per interviewer, so `key` is
  `null` and `label` holds the transcribed text.

`interview_1` also carries `strengths` and `growth_areas` — the two 3-row grids, each row
`{index, prof_soft_skills, personal_qualities}` — plus `comments`,
`hr_department_recommendation`, `test_results_bud` and `test_results_fed`. The older
revision of this template prints a further «Выводы» box below the comments — `conclusions`,
null on sheets that do not have it.

`interview_2` instead carries `requester_decision` and `hr_decision`, each
`{full_name, position, comment}`.

`extra_notes` collects anything written outside every box — dates of birth, salary
ladders like `"ЗП: 2мес. - 20000, 3/4 - 25000, с 5-го 30000"`, target departments. These
are common on real sheets and have no home field.

A blank box comes back as `null`. That is a correct answer, not a failure — plenty of
these rows are legitimately left empty.

### Confidence and review

Handwriting is not read perfectly, so nothing is presented as certain. `field_confidence`
scores each field on **legibility**, and `needs_review` is set when any of the following
holds:

* a filled-in critical field scores below `0.75`, or carries no score at all;
* the sheet average is below `0.80`;
* the printed title could not be matched to a known template;
* the page had a quality problem (blur, glare, a washed-out photocopy, a cropped edge).

Critical fields are the ones that drive downstream automation and are also the easiest to
misread: `candidate_name`, `interview_date`, the four time fields,
`parameters.salary_expectation` and `parameters.planned_start_date`.

Treat `needs_review: true` as "a human must confirm this before it counts".

* `GET /api/onef/interview-forms/review-queue?candidate_id=&limit=` — everything still
  awaiting a human.
* `GET /api/onef/interview-forms/results/{id}` — one recognised sheet.
* `POST /api/onef/interview-forms/results/{id}/review` — record the human verdict:

  ```json
  { "corrected_fields": { "candidate_name": "Саидов Самиуллох" }, "reviewed_by": "uuid" }
  ```

  `corrected_fields` must be an object shaped like `fields`. It is stored *alongside*
  the original — `fields` is never overwritten — so what the model read stays auditable
  next to what HR judged correct. Consumers should prefer `corrected_fields` when it is
  present.

### Notes for the sending side

* **Orientation is handled for you.** These sheets get laid sideways on a desk, so the
  page is often rotated inside a correctly-tagged frame and EXIF cannot describe it — in
  the reference set all ten phone photos are stored landscape with disagreeing
  orientation tags. We detect the true rotation from the page content, so send the photo
  as-is.
* **Resolution.** Anything above 2048px on the long edge is downscaled, because that is
  all the vision model uses. Below roughly 800px the handwriting stops being legible and
  the result is flagged.
* **The same sheet photographed twice** is normal and produces two entries. `image_sha256`
  on each result identifies byte-identical normalised pages.

## 4. Status Reference Table

### Candidate Statuses
- `new`: Just registered/applied.
- `reviewing`: CV is being reviewed by HR.
- `test_assigned`: Candidate has pending test invitations.
- `test_completed`: Candidate finished all assigned tests.
- `interview`: Candidate invited for an interview.
- `accepted`: Candidate passed and is hired.
- `rejected`: Candidate did not pass the selection process.

### Test Attempt Statuses
- `pending`: Invitation sent, link not yet accessed.
- `in_progress`: Candidate has started the test.
- `completed`: Test submitted, waiting for manual grading if needed.
- `needs_review`: MCQ finished, but contains open questions requiring manual review.
- `passed`: Score above threshold.
- `failed`: Score below threshold.
- `timeout`: Test closed automatically due to time limit.
- `escaped`: Candidate left the test session (heartbeat lost).
