//! Scores a submitted attempt against the questions it was taken with.
//!
//! Choice questions and text questions with a set answer are scored here.
//! Open answers are left for the AI check (`attempt_check_service`), which
//! fills in their points; until then they count 0 and are marked
//! `needs_review`. Questions without a right answer (survey items) are worth
//! nothing either way.

use serde_json::{json, Value as JsonValue};

pub struct Graded {
    /// One entry per question, in the shape `graded_answers` has always had.
    pub answers: Vec<JsonValue>,
    pub earned: f64,
    pub max: f64,
    /// Indices into `answers` of the open answers the AI must score.
    pub for_ai: Vec<usize>,
}

pub fn grade(questions: &[JsonValue], answers: &[JsonValue]) -> Graded {
    let mut out = Vec::with_capacity(questions.len());
    let mut for_ai = Vec::new();
    for (idx, q) in questions.iter().enumerate() {
        let qid = q.get("id").and_then(JsonValue::as_i64).filter(|i| *i > 0).unwrap_or(idx as i64 + 1);
        let given = answers
            .iter()
            .find(|a| a.get("question_id").and_then(JsonValue::as_i64) == Some(qid))
            .and_then(|a| a.get("answer").cloned())
            .unwrap_or(JsonValue::Null);
        let points = q.get("points").and_then(JsonValue::as_i64).unwrap_or(1).max(0);
        let text = q.get("question").and_then(JsonValue::as_str).unwrap_or("");
        let kind = q.get("type").and_then(JsonValue::as_str).unwrap_or("");
        let options: Vec<String> = q
            .get("options")
            .and_then(JsonValue::as_array)
            .map(|o| o.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect())
            .unwrap_or_default();
        let option = |i: i64| -> JsonValue {
            usize::try_from(i).ok().and_then(|i| options.get(i)).map(|o| json!(o)).unwrap_or(JsonValue::Null)
        };
        let mut entry = json!({
            "question_id": qid,
            "name": crate::services::survey::question_name(q),
            "question_text": text,
            "type": kind,
            "candidate_answer": given.clone(),
            "correct_answer": JsonValue::Null,
            "points_earned": 0,
            "max_points": points,
            "is_correct": JsonValue::Null,
        });

        match kind {
            "multiple_choice" => {
                let correct = q.get("correct_answer").and_then(JsonValue::as_i64).unwrap_or(-1);
                let scored = q.get("scored").and_then(JsonValue::as_bool).unwrap_or(true) && correct >= 0;
                let picked = given.as_i64().or_else(|| given.get("selected").and_then(JsonValue::as_i64));
                if let Some(p) = picked {
                    entry["candidate_answer"] = option(p);
                }
                if scored {
                    let ok = picked == Some(correct);
                    entry["correct_answer"] = option(correct);
                    entry["is_correct"] = json!(ok);
                    entry["points_earned"] = json!(if ok { points } else { 0 });
                } else {
                    entry["max_points"] = json!(0);
                }
            }
            "multiple_select" => {
                let mut correct: Vec<i64> = q
                    .get("correct_answers")
                    .and_then(JsonValue::as_array)
                    .map(|a| a.iter().filter_map(JsonValue::as_i64).collect())
                    .unwrap_or_default();
                correct.sort_unstable();
                correct.dedup();
                let scored = q.get("scored").and_then(JsonValue::as_bool).unwrap_or(true) && !correct.is_empty();
                let mut picked: Vec<i64> = match &given {
                    JsonValue::Array(items) => items.iter().filter_map(JsonValue::as_i64).collect(),
                    JsonValue::Number(n) => n.as_i64().into_iter().collect(),
                    _ => Vec::new(),
                };
                picked.sort_unstable();
                picked.dedup();
                if !given.is_null() {
                    entry["candidate_answer"] = json!(picked.iter().map(|i| option(*i)).collect::<Vec<_>>());
                }
                if scored {
                    // Right only when exactly the right options are ticked.
                    let ok = picked == correct;
                    entry["correct_answer"] = json!(correct.iter().map(|i| option(*i)).collect::<Vec<_>>());
                    entry["is_correct"] = json!(ok);
                    entry["points_earned"] = json!(if ok { points } else { 0 });
                } else {
                    entry["max_points"] = json!(0);
                }
            }
            "short_answer" => {
                let answer = match &given {
                    JsonValue::String(s) => s.trim().to_string(),
                    JsonValue::Null => String::new(),
                    other => other.to_string(),
                };
                if let Some(expected) = q.get("correct_text").and_then(JsonValue::as_str) {
                    let ok = normalize(&answer) == normalize(expected);
                    entry["correct_answer"] = json!(expected);
                    entry["is_correct"] = json!(ok);
                    entry["points_earned"] = json!(if ok { points } else { 0 });
                } else if answer.is_empty() {
                    // Nothing to read: no points, nothing for the AI.
                    entry["is_correct"] = json!(false);
                } else {
                    entry["needs_review"] = json!(true);
                    for_ai.push(out.len());
                }
            }
            _ => {
                // Code tasks are checked by a person.
                entry["needs_review"] = json!(true);
            }
        }
        out.push(entry);
    }
    let earned = out.iter().filter_map(|a| a["points_earned"].as_f64()).sum();
    let max = out.iter().filter_map(|a| a["max_points"].as_f64()).sum();
    Graded { answers: out, earned, max, for_ai }
}

/// Points the AI gave an open answer. `is_correct` means at least half.
pub fn apply_ai_points(entry: &mut JsonValue, points: f64, comment: Option<&str>) {
    let max = entry["max_points"].as_f64().unwrap_or(0.0);
    let points = points.clamp(0.0, max).round();
    entry["points_earned"] = json!(points as i64);
    entry["is_correct"] = json!(max > 0.0 && points >= max / 2.0);
    entry["needs_review"] = json!(false);
    entry["graded_by"] = json!("ai");
    if let Some(c) = comment.map(str::trim).filter(|c| !c.is_empty()) {
        entry["ai_comment"] = json!(c);
    }
}

pub fn totals(answers: &[JsonValue]) -> (f64, f64) {
    let earned = answers.iter().filter_map(|a| a["points_earned"].as_f64()).sum();
    let max = answers.iter().filter_map(|a| a["max_points"].as_f64()).sum();
    (earned, max)
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn questions() -> Vec<JsonValue> {
        crate::services::survey::questions_from_survey(&json!({ "elements": [
            { "type": "radiogroup", "name": "q1", "choices": ["a", "b"], "correctAnswer": "b", "score": 2 },
            { "type": "checkbox", "name": "q2", "choices": ["x", "y", "z"], "correctAnswer": ["x", "z"] },
            { "type": "rating", "name": "q3" },
            { "type": "text", "name": "q4", "correctAnswer": "Четыре" },
            { "type": "comment", "name": "q5", "score": 4 },
            { "type": "comment", "name": "q6" }
        ] }))
        .unwrap()
    }

    #[test]
    fn choices_and_set_answers_are_scored_open_ones_wait_for_the_ai() {
        let answers = json!([
            {"question_id": 1, "answer": 1},
            {"question_id": 2, "answer": [2, 0]},
            {"question_id": 3, "answer": 4},
            {"question_id": 4, "answer": "  четыре "},
            {"question_id": 5, "answer": "Подробный ответ"}
        ]);
        let g = grade(&questions(), answers.as_array().unwrap());
        assert_eq!(g.answers[0]["points_earned"], 2);
        assert_eq!(g.answers[0]["candidate_answer"], "b");
        assert_eq!(g.answers[1]["is_correct"], true);
        assert_eq!(g.answers[2]["max_points"], 0);
        assert_eq!(g.answers[2]["candidate_answer"], "5");
        assert_eq!(g.answers[3]["points_earned"], 1);
        assert_eq!(g.answers[4]["needs_review"], true);
        // An empty open answer scores 0 without asking the AI.
        assert_eq!(g.answers[5]["is_correct"], false);
        assert_eq!(g.for_ai, vec![4]);
        assert_eq!(g.earned, 4.0);
        assert_eq!(g.max, 2.0 + 1.0 + 1.0 + 4.0 + 1.0);
    }

    #[test]
    fn a_wrong_tick_fails_the_whole_checkbox() {
        let answers = json!([{"question_id": 2, "answer": [0]}]);
        let g = grade(&questions(), answers.as_array().unwrap());
        assert_eq!(g.answers[1]["is_correct"], false);
        assert_eq!(g.answers[1]["points_earned"], 0);
    }

    #[test]
    fn ai_points_are_clamped_to_the_question() {
        let mut entry = json!({"max_points": 4, "points_earned": 0, "needs_review": true});
        apply_ai_points(&mut entry, 9.0, Some("хорошо"));
        assert_eq!(entry["points_earned"], 4);
        assert_eq!(entry["is_correct"], true);
        assert_eq!(entry["needs_review"], false);
        apply_ai_points(&mut entry, 1.0, None);
        assert_eq!(entry["is_correct"], false);
    }

    #[test]
    fn native_multiple_choice_still_scores() {
        let native = vec![json!({ "id": 1, "type": "multiple_choice", "question": "t", "points": 10,
                                  "options": ["t", "e"], "correct_answer": 0, "explanation": null })];
        let g = grade(&native, json!([{"question_id": 1, "answer": 0}]).as_array().unwrap());
        assert_eq!(g.earned, 10.0);
        assert_eq!(g.answers[0]["name"], "q1");
    }
}
