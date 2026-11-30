//! Tests written in 1F's survey editor (SurveyJS JSON) and the platform's own
//! question format, both ways.
//!
//! An imported question keeps its SurveyJS `name`, so answers sent by name
//! (`POST /attempts/external`) find it, and 1F reads results back by the same
//! name. Choice questions become `multiple_choice` (one answer) or
//! `multiple_select` (several), text questions `short_answer`; `display` keeps
//! the SurveyJS type so the test page can draw it the same way.

use serde_json::{json, Map, Value as JsonValue};

pub const SUPPORTED_TYPES: [&str; 7] =
    ["radiogroup", "checkbox", "dropdown", "boolean", "text", "comment", "rating"];

/// More rating steps than this is not a rating scale.
const MAX_RATING_STEPS: usize = 21;

/// The platform questions for a SurveyJS test, in page order. The error is a
/// Russian sentence naming the question at fault, sent to 1F as `detail`.
pub fn questions_from_survey(survey: &JsonValue) -> Result<Vec<JsonValue>, String> {
    let elements = survey_elements(survey)?;
    if elements.is_empty() {
        return Err("В тесте нет ни одного вопроса".into());
    }
    let mut seen = std::collections::HashSet::new();
    let mut questions = Vec::with_capacity(elements.len());
    for (idx, el) in elements.iter().enumerate() {
        let number = idx + 1;
        let kind = el.get("type").and_then(JsonValue::as_str).unwrap_or("").trim().to_lowercase();
        let name = match el.get("name") {
            Some(JsonValue::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            Some(JsonValue::Number(n)) => n.to_string(),
            _ => return Err(format!("Вопрос №{}: нет поля name", number)),
        };
        if !seen.insert(name.clone()) {
            return Err(format!("Вопрос «{}»: name повторяется", name));
        }
        if !SUPPORTED_TYPES.contains(&kind.as_str()) {
            return Err(format!(
                "Вопрос «{}»: тип «{}» не поддерживается. Поддерживаются: {}",
                name,
                if kind.is_empty() { "—" } else { &kind },
                SUPPORTED_TYPES.join(", ")
            ));
        }
        questions.push(question_from_element(number, &name, &kind, el)?);
    }
    Ok(questions)
}

/// The topics of a presentation task: the titles of its elements.
pub fn presentation_themes(survey: &JsonValue) -> Vec<String> {
    survey_elements(survey)
        .unwrap_or_default()
        .iter()
        .filter_map(|el| loc(el.get("title")).or_else(|| loc(el.get("name"))))
        .filter(|t| !t.trim().is_empty())
        .collect()
}

fn survey_elements(survey: &JsonValue) -> Result<Vec<JsonValue>, String> {
    if !survey.is_object() {
        return Err("survey должен быть объектом SurveyJS".into());
    }
    let mut out = Vec::new();
    if let Some(pages) = survey.get("pages").and_then(JsonValue::as_array) {
        for page in pages {
            collect(page.get("elements").or_else(|| page.get("questions")), &mut out);
        }
    } else {
        collect(survey.get("elements").or_else(|| survey.get("questions")), &mut out);
    }
    Ok(out)
}

/// Panels only group questions; their questions are taken in order.
fn collect(elements: Option<&JsonValue>, out: &mut Vec<JsonValue>) {
    for el in elements.and_then(JsonValue::as_array).into_iter().flatten() {
        if el.get("type").and_then(JsonValue::as_str) == Some("panel") {
            collect(el.get("elements").or_else(|| el.get("questions")), out);
        } else {
            out.push(el.clone());
        }
    }
}

fn question_from_element(id: usize, name: &str, kind: &str, el: &JsonValue) -> Result<JsonValue, String> {
    let title = loc(el.get("title")).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| name.to_string());
    let points = el
        .get("score")
        .and_then(|s| s.as_f64().or_else(|| s.as_str().and_then(|t| t.trim().parse().ok())))
        .map(|s| s.round() as i64)
        .filter(|s| *s >= 0)
        .unwrap_or(1);
    // Every question of a test is answered unless 1F marks it optional.
    let required = el.get("isRequired").and_then(JsonValue::as_bool).unwrap_or(true);
    let correct = el.get("correctAnswer").filter(|v| !v.is_null());

    let mut q = Map::new();
    q.insert("id".into(), json!(id));
    q.insert("name".into(), json!(name));
    q.insert("display".into(), json!(kind));
    q.insert("question".into(), json!(title));
    if let Some(d) = loc(el.get("description")).filter(|d| !d.trim().is_empty()) {
        q.insert("description".into(), json!(d));
    }
    q.insert("required".into(), json!(required));

    match kind {
        "radiogroup" | "dropdown" | "boolean" | "rating" => {
            let (texts, values) = match kind {
                "boolean" => boolean_choices(el),
                "rating" => rating_choices(el, name)?,
                _ => choices(el, name)?,
            };
            let correct_idx = match correct {
                Some(c) => Some(index_of(&values, &texts, c).ok_or_else(|| {
                    format!("Вопрос «{}»: correctAnswer {} нет среди вариантов", name, c)
                })?),
                None => None,
            };
            q.insert("type".into(), json!("multiple_choice"));
            q.insert("options".into(), json!(texts));
            q.insert("option_values".into(), JsonValue::Array(values));
            // A choice without a right answer (a survey item) is not scored.
            q.insert("correct_answer".into(), json!(correct_idx.map(|i| i as i64).unwrap_or(-1)));
            q.insert("scored".into(), json!(correct_idx.is_some()));
            q.insert("points".into(), json!(if correct_idx.is_some() { points } else { 0 }));
            q.insert("explanation".into(), JsonValue::Null);
        }
        "checkbox" => {
            let (texts, values) = choices(el, name)?;
            let correct_idx = match correct {
                Some(JsonValue::Array(items)) => Some(
                    items
                        .iter()
                        .map(|c| {
                            index_of(&values, &texts, c).ok_or_else(|| {
                                format!("Вопрос «{}»: correctAnswer {} нет среди вариантов", name, c)
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                Some(single) => Some(vec![index_of(&values, &texts, single).ok_or_else(|| {
                    format!("Вопрос «{}»: correctAnswer {} нет среди вариантов", name, single)
                })?]),
                None => None,
            };
            q.insert("type".into(), json!("multiple_select"));
            q.insert("options".into(), json!(texts));
            q.insert("option_values".into(), JsonValue::Array(values));
            q.insert("correct_answers".into(), json!(correct_idx.clone().unwrap_or_default()));
            q.insert("scored".into(), json!(correct_idx.is_some()));
            q.insert("points".into(), json!(if correct_idx.is_some() { points } else { 0 }));
        }
        _ => {
            // text | comment
            q.insert("type".into(), json!("short_answer"));
            q.insert("points".into(), json!(points));
            q.insert("scored".into(), json!(true));
            q.insert("min_chars".into(), json!(1));
            match correct {
                Some(c) => {
                    q.insert("correct_text".into(), json!(value_text(c)));
                    q.insert("ai_grading".into(), json!(false));
                }
                None => {
                    q.insert("ai_grading".into(), json!(true));
                }
            }
            if let Some(input) = el.get("inputType").and_then(JsonValue::as_str) {
                q.insert("input_type".into(), json!(input));
            }
        }
    }
    Ok(JsonValue::Object(q))
}

fn choices(el: &JsonValue, name: &str) -> Result<(Vec<String>, Vec<JsonValue>), String> {
    let items = el.get("choices").and_then(JsonValue::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return Err(format!("Вопрос «{}»: нет вариантов ответа (choices)", name));
    }
    let mut texts = Vec::with_capacity(items.len());
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        match item {
            JsonValue::Object(ref obj) => {
                let value = obj.get("value").cloned().unwrap_or(JsonValue::Null);
                if value.is_null() {
                    return Err(format!("Вопрос «{}»: у варианта нет value", name));
                }
                texts.push(loc(obj.get("text")).unwrap_or_else(|| value_text(&value)));
                values.push(value);
            }
            JsonValue::Null => {}
            other => {
                texts.push(value_text(&other));
                values.push(other);
            }
        }
    }
    Ok((texts, values))
}

fn boolean_choices(el: &JsonValue) -> (Vec<String>, Vec<JsonValue>) {
    let yes = loc(el.get("labelTrue")).unwrap_or_else(|| "Да".into());
    let no = loc(el.get("labelFalse")).unwrap_or_else(|| "Нет".into());
    let yes_value = el.get("valueTrue").cloned().unwrap_or(json!(true));
    let no_value = el.get("valueFalse").cloned().unwrap_or(json!(false));
    (vec![yes, no], vec![yes_value, no_value])
}

fn rating_choices(el: &JsonValue, name: &str) -> Result<(Vec<String>, Vec<JsonValue>), String> {
    if el.get("rateValues").and_then(JsonValue::as_array).is_some_and(|v| !v.is_empty()) {
        let mut copy = el.clone();
        copy["choices"] = el["rateValues"].clone();
        return choices(&copy, name);
    }
    let num = |key: &str, default: f64| el.get(key).and_then(JsonValue::as_f64).unwrap_or(default);
    let (min, max, step) = (num("rateMin", 1.0), num("rateMax", 5.0), num("rateStep", 1.0));
    if step <= 0.0 || max < min || ((max - min) / step) as usize + 1 > MAX_RATING_STEPS {
        return Err(format!("Вопрос «{}»: шкала rateMin–rateMax задана неверно", name));
    }
    let mut texts = Vec::new();
    let mut values = Vec::new();
    let mut v = min;
    while v <= max + 1e-9 {
        let value = if v.fract() == 0.0 { json!(v as i64) } else { json!(v) };
        texts.push(value_text(&value));
        values.push(value);
        v += step;
    }
    Ok((texts, values))
}

/// The index of an answer among the choices: by value, then by the text shown.
fn index_of(values: &[JsonValue], texts: &[String], wanted: &JsonValue) -> Option<usize> {
    values
        .iter()
        .position(|v| same_value(v, wanted))
        .or_else(|| {
            let w = value_text(wanted);
            texts.iter().position(|t| t.trim().eq_ignore_ascii_case(w.trim()))
        })
}

fn same_value(a: &JsonValue, b: &JsonValue) -> bool {
    a == b || value_text(a).trim() == value_text(b).trim()
}

fn value_text(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => s.clone(),
        JsonValue::Null => String::new(),
        other => other.to_string(),
    }
}

/// A SurveyJS localizable string: plain, or `{"ru": …, "default": …}`.
fn loc(v: Option<&JsonValue>) -> Option<String> {
    match v? {
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Object(map) => ["ru", "default", "en"]
            .iter()
            .find_map(|k| map.get(*k).and_then(JsonValue::as_str))
            .or_else(|| map.values().find_map(JsonValue::as_str))
            .map(str::to_string),
        JsonValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Answers sent by question name, in SurveyJS's own shapes, turned into the
/// `[{question_id, answer}]` the platform stores for a test taken in Telegram.
pub fn answers_by_name(questions: &[JsonValue], answers: &[JsonValue]) -> Result<Vec<JsonValue>, String> {
    let mut out = Vec::with_capacity(answers.len());
    for (idx, a) in answers.iter().enumerate() {
        let name = match a.get("name") {
            Some(JsonValue::String(s)) => s.trim().to_string(),
            Some(JsonValue::Number(n)) => n.to_string(),
            _ => return Err(format!("Ответ №{}: нет поля name", idx + 1)),
        };
        let q = questions
            .iter()
            .find(|q| question_name(q) == name)
            .ok_or_else(|| format!("Вопроса «{}» нет в этой версии теста", name))?;
        let qid = q.get("id").and_then(JsonValue::as_i64).unwrap_or(0);
        let value = a.get("value").cloned().unwrap_or(JsonValue::Null);
        if value.is_null() {
            continue;
        }
        let texts: Vec<String> = q
            .get("options")
            .and_then(JsonValue::as_array)
            .map(|o| o.iter().map(value_text).collect())
            .unwrap_or_default();
        let values: Vec<JsonValue> = q
            .get("option_values")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_else(|| texts.iter().map(|t| json!(t)).collect());
        let answer = match q.get("type").and_then(JsonValue::as_str) {
            Some("multiple_choice") => json!(index_of(&values, &texts, &value).ok_or_else(|| {
                format!("Вопрос «{}»: ответа {} нет среди вариантов", name, value)
            })?),
            Some("multiple_select") => {
                let items = match value {
                    JsonValue::Array(items) => items,
                    single => vec![single],
                };
                let picked = items
                    .iter()
                    .map(|v| {
                        index_of(&values, &texts, v).ok_or_else(|| {
                            format!("Вопрос «{}»: ответа {} нет среди вариантов", name, v)
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                json!(picked)
            }
            _ => json!(value_text(&value)),
        };
        out.push(json!({ "question_id": qid, "answer": answer }));
    }
    Ok(out)
}

/// The name 1F knows a question by: its SurveyJS name, or `q<id>` for a
/// question written on the platform.
pub fn question_name(q: &JsonValue) -> String {
    q.get("name")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("q{}", q.get("id").and_then(JsonValue::as_i64).unwrap_or(0)))
}

/// A platform test's questions as SurveyJS JSON, with right answers and
/// points, in the shape `POST /tests/import` takes back.
pub fn survey_from_questions(questions: &JsonValue) -> JsonValue {
    let mut elements = Vec::new();
    for q in questions.as_array().into_iter().flatten() {
        let name = question_name(q);
        let title = q.get("question").and_then(JsonValue::as_str).unwrap_or("").to_string();
        let points = q.get("points").and_then(JsonValue::as_i64).unwrap_or(1);
        let options: Vec<JsonValue> = q.get("options").and_then(JsonValue::as_array).cloned().unwrap_or_default();
        let values: Vec<JsonValue> = q
            .get("option_values")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_else(|| options.clone());
        let choices: Vec<JsonValue> = options
            .iter()
            .zip(values.iter())
            .map(|(t, v)| if t == v { t.clone() } else { json!({ "value": v, "text": t }) })
            .collect();
        let mut el = Map::new();
        el.insert("name".into(), json!(name));
        el.insert("title".into(), json!(title));
        if let Some(d) = q.get("description").and_then(JsonValue::as_str) {
            el.insert("description".into(), json!(d));
        }
        match q.get("type").and_then(JsonValue::as_str) {
            Some("multiple_choice") => {
                let display = q.get("display").and_then(JsonValue::as_str).unwrap_or("radiogroup");
                el.insert("type".into(), json!(display));
                match display {
                    "boolean" => {
                        el.insert("labelTrue".into(), options.first().cloned().unwrap_or(json!("Да")));
                        el.insert("labelFalse".into(), options.get(1).cloned().unwrap_or(json!("Нет")));
                    }
                    "rating" => {
                        el.insert("rateValues".into(), JsonValue::Array(choices.clone()));
                    }
                    _ => {
                        el.insert("choices".into(), JsonValue::Array(choices.clone()));
                    }
                }
                let correct = q.get("correct_answer").and_then(JsonValue::as_i64).unwrap_or(-1);
                if correct >= 0 {
                    if let Some(v) = values.get(correct as usize) {
                        el.insert("correctAnswer".into(), v.clone());
                        el.insert("score".into(), json!(points));
                    }
                }
            }
            Some("multiple_select") => {
                el.insert("type".into(), json!("checkbox"));
                el.insert("choices".into(), JsonValue::Array(choices.clone()));
                let correct: Vec<JsonValue> = q
                    .get("correct_answers")
                    .and_then(JsonValue::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|i| i.as_u64().and_then(|i| values.get(i as usize)).cloned())
                    .collect();
                if !correct.is_empty() {
                    el.insert("correctAnswer".into(), JsonValue::Array(correct));
                    el.insert("score".into(), json!(points));
                }
            }
            Some("code") => {
                let language = q.get("language").and_then(JsonValue::as_str).unwrap_or("");
                el.insert("type".into(), json!("comment"));
                el.insert(
                    "description".into(),
                    json!(format!("Задание на программирование ({})", language).replace(" ()", "")),
                );
                el.insert("score".into(), json!(points));
            }
            _ => {
                let display = q.get("display").and_then(JsonValue::as_str).unwrap_or("comment");
                el.insert("type".into(), json!(if display == "text" { "text" } else { "comment" }));
                if let Some(c) = q.get("correct_text").and_then(JsonValue::as_str) {
                    el.insert("correctAnswer".into(), json!(c));
                }
                el.insert("score".into(), json!(points));
            }
        }
        el.insert(
            "isRequired".into(),
            json!(q.get("required").and_then(JsonValue::as_bool) != Some(false)),
        );
        elements.push(JsonValue::Object(el));
    }
    json!({ "pages": [{ "name": "page1", "elements": elements }] })
}

/// One candidate's copy of the questions: question order and/or option order
/// shuffled as the test asks, right answers remapped so the copy grades
/// correctly. Yes/no and rating scales keep their order.
pub fn shuffled<R: rand::Rng>(questions: &JsonValue, shuffle_questions: bool, shuffle_options: bool, rng: &mut R) -> JsonValue {
    use rand::seq::SliceRandom;
    let Some(items) = questions.as_array() else {
        return questions.clone();
    };
    let mut items = items.clone();
    if shuffle_options {
        for q in items.iter_mut() {
            let kind = q.get("type").and_then(JsonValue::as_str).unwrap_or("");
            let display = q.get("display").and_then(JsonValue::as_str).unwrap_or("");
            if !matches!(kind, "multiple_choice" | "multiple_select") || matches!(display, "boolean" | "rating") {
                continue;
            }
            let Some(options) = q.get("options").and_then(JsonValue::as_array).cloned() else {
                continue;
            };
            let mut order: Vec<usize> = (0..options.len()).collect();
            order.shuffle(rng);
            // new position of each old index
            let mut moved = vec![0usize; order.len()];
            for (new_pos, old) in order.iter().enumerate() {
                moved[*old] = new_pos;
            }
            q["options"] = json!(order.iter().map(|&i| options[i].clone()).collect::<Vec<_>>());
            if let Some(values) = q.get("option_values").and_then(JsonValue::as_array).cloned() {
                if values.len() == order.len() {
                    q["option_values"] = json!(order.iter().map(|&i| values[i].clone()).collect::<Vec<_>>());
                }
            }
            if let Some(c) = q.get("correct_answer").and_then(JsonValue::as_i64) {
                if c >= 0 && (c as usize) < moved.len() {
                    q["correct_answer"] = json!(moved[c as usize]);
                }
            }
            if let Some(cs) = q.get("correct_answers").and_then(JsonValue::as_array).cloned() {
                let mut remapped: Vec<usize> = cs
                    .iter()
                    .filter_map(JsonValue::as_u64)
                    .filter(|&c| (c as usize) < moved.len())
                    .map(|c| moved[c as usize])
                    .collect();
                remapped.sort_unstable();
                q["correct_answers"] = json!(remapped);
            }
        }
    }
    if shuffle_questions {
        items.shuffle(rng);
    }
    JsonValue::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> JsonValue {
        json!({ "pages": [ { "elements": [
            { "type": "radiogroup", "name": "q1", "title": "Столица Таджикистана?",
              "choices": ["Худжанд", "Душанбе", "Бохтар"], "correctAnswer": "Душанбе", "score": 2 },
            { "type": "checkbox", "name": "q2", "title": "Чётные",
              "choices": [ {"value": 1, "text": "Один"}, {"value": 2, "text": "Два"}, {"value": 4, "text": "Четыре"} ],
              "correctAnswer": [2, 4] },
            { "type": "panel", "name": "p", "elements": [
                { "type": "boolean", "name": "q3", "title": "Земля круглая?", "correctAnswer": true },
                { "type": "rating", "name": "q4", "title": "Оцените", "rateMax": 3 }
            ] },
            { "type": "dropdown", "name": "q5", "title": {"ru": "Город", "default": "City"},
              "choices": ["A", "B"], "correctAnswer": "B" },
            { "type": "text", "name": "q6", "title": "2+2", "correctAnswer": "4" },
            { "type": "comment", "name": "q7", "title": "Опишите опыт", "isRequired": false }
        ] } ] })
    }

    #[test]
    fn every_supported_type_is_imported() {
        let qs = questions_from_survey(&sample()).unwrap();
        assert_eq!(qs.len(), 7);
        assert_eq!(qs[0]["type"], "multiple_choice");
        assert_eq!(qs[0]["correct_answer"], 1);
        assert_eq!(qs[0]["points"], 2);
        assert_eq!(qs[1]["type"], "multiple_select");
        assert_eq!(qs[1]["correct_answers"], json!([1, 2]));
        assert_eq!(qs[1]["options"], json!(["Один", "Два", "Четыре"]));
        assert_eq!(qs[2]["display"], "boolean");
        assert_eq!(qs[2]["correct_answer"], 0);
        // A rating without a right answer is a survey item, worth nothing.
        assert_eq!(qs[3]["options"], json!(["1", "2", "3"]));
        assert_eq!(qs[3]["points"], 0);
        assert_eq!(qs[3]["scored"], false);
        assert_eq!(qs[4]["question"], "Город");
        assert_eq!(qs[5]["correct_text"], "4");
        assert_eq!(qs[6]["type"], "short_answer");
        assert_eq!(qs[6]["ai_grading"], true);
        assert_eq!(qs[6]["required"], false);
        assert_eq!(qs[6]["id"], 7);
    }

    #[test]
    fn an_unsupported_type_names_the_question() {
        let survey = json!({ "elements": [ { "type": "matrix", "name": "m1", "title": "x" } ] });
        let err = questions_from_survey(&survey).unwrap_err();
        assert!(err.contains("«m1»") && err.contains("«matrix»"), "{}", err);
    }

    #[test]
    fn a_wrong_correct_answer_is_refused() {
        let survey = json!({ "elements": [
            { "type": "radiogroup", "name": "q1", "choices": ["a", "b"], "correctAnswer": "c" } ] });
        assert!(questions_from_survey(&survey).unwrap_err().contains("correctAnswer"));
    }

    #[test]
    fn answers_by_name_become_indices() {
        let qs = questions_from_survey(&sample()).unwrap();
        let answers = json!([
            {"name": "q1", "value": "Душанбе"},
            {"name": "q2", "value": [2, 4]},
            {"name": "q3", "value": true},
            {"name": "q4", "value": 3},
            {"name": "q7", "value": "Работал бухгалтером"}
        ]);
        let out = answers_by_name(&qs, answers.as_array().unwrap()).unwrap();
        assert_eq!(out[0], json!({"question_id": 1, "answer": 1}));
        assert_eq!(out[1], json!({"question_id": 2, "answer": [1, 2]}));
        assert_eq!(out[2], json!({"question_id": 3, "answer": 0}));
        assert_eq!(out[3], json!({"question_id": 4, "answer": 2}));
        assert_eq!(out[4], json!({"question_id": 7, "answer": "Работал бухгалтером"}));
        let bad = json!([{"name": "zzz", "value": 1}]);
        assert!(answers_by_name(&qs, bad.as_array().unwrap()).is_err());
    }

    #[test]
    fn export_imports_back_to_the_same_questions() {
        let qs = questions_from_survey(&sample()).unwrap();
        let again = questions_from_survey(&survey_from_questions(&json!(qs))).unwrap();
        for (a, b) in qs.iter().zip(again.iter()) {
            for key in ["type", "name", "options", "correct_answer", "correct_answers", "points", "correct_text", "required"] {
                assert_eq!(a.get(key), b.get(key), "{} of {}", key, a["name"]);
            }
        }
    }

    #[test]
    fn a_shuffled_copy_still_grades_right() {
        use rand::SeedableRng;
        let qs = json!(questions_from_survey(&sample()).unwrap());
        for seed in 0..20u64 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let copy = shuffled(&qs, true, true, &mut rng);
            let items = copy.as_array().unwrap();
            assert_eq!(items.len(), 7);
            // The right option text is the same whatever its new place.
            let q1 = items.iter().find(|q| q["name"] == "q1").unwrap();
            let i = q1["correct_answer"].as_u64().unwrap() as usize;
            assert_eq!(q1["options"][i], "Душанбе");
            let q2 = items.iter().find(|q| q["name"] == "q2").unwrap();
            let picked: Vec<&str> = q2["correct_answers"].as_array().unwrap().iter()
                .map(|i| q2["options"][i.as_u64().unwrap() as usize].as_str().unwrap()).collect();
            let mut picked = picked; picked.sort();
            assert_eq!(picked, vec!["Два", "Четыре"]);
            let q3 = items.iter().find(|q| q["name"] == "q3").unwrap();
            assert_eq!(q3["options"], json!(["Да", "Нет"]));
            // Answers by name still map onto the shuffled copy.
            let answers = answers_by_name(items, json!([{"name": "q1", "value": "Душанбе"}]).as_array().unwrap()).unwrap();
            let g = crate::services::test_grading::grade(items, &answers);
            let q1g = g.answers.iter().find(|a| a["name"] == "q1").unwrap();
            assert_eq!(q1g["is_correct"], true);
        }
    }

    #[test]
    fn a_native_question_exports_as_radiogroup() {
        let native = json!([{ "id": 1, "type": "multiple_choice", "question": "2+2", "points": 3,
                              "options": ["3", "4"], "correct_answer": 1, "explanation": null }]);
        let s = survey_from_questions(&native);
        let el = &s["pages"][0]["elements"][0];
        assert_eq!(el["type"], "radiogroup");
        assert_eq!(el["name"], "q1");
        assert_eq!(el["correctAnswer"], "4");
        assert_eq!(el["score"], 3);
    }
}
