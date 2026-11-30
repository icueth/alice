//! A fixed fake judge for precise recall: a local HTTP server that answers the Jev request
//! format. Its grades depend only on the text it is sent (the share of the query's character
//! trigrams found in the result's block), so two runs that send the same text get the same
//! grades, and a run that sends different text (a gate that changed a result) may not.

use axum::{Router, body::Bytes, routing::post};
use std::collections::HashSet;

fn trigrams(s: &str) -> HashSet<String> {
    let chars: Vec<char> = s
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .collect();
    chars
        .windows(3)
        .filter(|w| !w.iter().all(|c| *c == ' '))
        .map(|w| w.iter().collect())
        .collect()
}

/// P(answers) for a result block given the query.
pub fn grade(query: &str, block: &str) -> f64 {
    let q = trigrams(query);
    if q.is_empty() {
        return 0.05;
    }
    let b = trigrams(block);
    let shared = q.iter().filter(|t| b.contains(*t)).count() as f64 / q.len() as f64;
    // Rounded so float noise cannot reorder two equal grades.
    ((0.02 + 0.96 * shared) * 1000.0).round() / 1000.0
}

pub fn answer(body: &[u8]) -> serde_json::Value {
    let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let state = req["state"].as_str().unwrap_or_default();
    let query = state
        .strip_prefix("Query: ")
        .and_then(|s| s.split('\n').next())
        .unwrap_or_default();
    let mut answers = serde_json::Map::new();
    let questions = req["questions"].as_object().cloned().unwrap_or_default();
    for (qid, q) in &questions {
        let options: Vec<String> = q["criteria"]
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let p = qid
            .strip_prefix("r_")
            .and_then(|k| k.parse::<usize>().ok())
            .map(|k| {
                let block = state
                    .split(&format!("Result {k} ("))
                    .nth(1)
                    .unwrap_or("")
                    .split("\nResult ")
                    .next()
                    .unwrap_or("");
                // Only the title and body: the header line holds the memory's age, which moves
                // with the clock.
                let content = block.split_once('\n').map_or("", |(_, rest)| rest);
                grade(query, content)
            });
        let (choice, probs): (String, serde_json::Map<String, serde_json::Value>) = match p {
            Some(p) if options.iter().any(|o| o == "answers") => {
                let rest = options.len().saturating_sub(2).max(1) as f64;
                (
                    if p >= 0.5 { "answers" } else { "unrelated" }.into(),
                    options
                        .iter()
                        .map(|o| {
                            let v = match o.as_str() {
                                "answers" => p,
                                "unrelated" => (1.0 - p - 0.01).max(0.0),
                                _ => 0.01 / rest,
                            };
                            (o.clone(), serde_json::json!(v))
                        })
                        .collect(),
                )
            }
            // Any other question: the no-op choice when there is one, else the first.
            _ => {
                let pick = options
                    .iter()
                    .find(|o| o.as_str() == "unrelated" || o.as_str() == "none")
                    .or(options.first())
                    .cloned()
                    .unwrap_or_default();
                (
                    pick.clone(),
                    options
                        .iter()
                        .map(|o| {
                            (
                                o.clone(),
                                serde_json::json!(if *o == pick { 1.0 } else { 0.0 }),
                            )
                        })
                        .collect(),
                )
            }
        };
        answers.insert(
            qid.clone(),
            serde_json::json!({"type": "choice", "choice": choice, "confidence": 0.9, "probabilities": probs}),
        );
    }
    serde_json::json!({"model": "jev-1.13.0", "answers": answers,
        "usage": {"input_tokens": 800, "output_tokens": 0}})
}

/// Serves the fake judge on 127.0.0.1; returns its port.
pub async fn serve() -> anyhow::Result<u16> {
    let app = Router::new().fallback(post(|body: Bytes| async move { axum::Json(answer(&body)) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_follow_the_text_and_repeat() {
        let body = serde_json::json!({
            "state": "Query: what port does orchid-gateway listen on\n\nResult 1 (written today, kind fact):\nTitle: orchid-gateway\norchid-gateway listens on port 4100\n\nResult 2 (written today, kind fact):\nTitle: scheduler\nthe scheduler keeps data in s3\n",
            "questions": {
                "r_1": {"criteria": {"answers": "", "partly": "", "unrelated": ""}},
                "r_2": {"criteria": {"answers": "", "partly": "", "unrelated": ""}},
            }
        });
        let a = answer(&serde_json::to_vec(&body).unwrap());
        let b = answer(&serde_json::to_vec(&body).unwrap());
        assert_eq!(a, b);
        let p = |r: &str| {
            a["answers"][r]["probabilities"]["answers"]
                .as_f64()
                .unwrap()
        };
        assert!(p("r_1") > p("r_2"), "{a}");
        assert_eq!(a["answers"]["r_1"]["choice"], "answers");
    }
}
