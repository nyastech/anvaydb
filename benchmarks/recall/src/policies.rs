//! V08a: whether every policy has a majority of votes and a review that is left.

use serde_json::{Value, json};

use crate::beliefs::{Known, TARGET, area, list, person, recall, subject};
use crate::server::Server;
use crate::{Result, data};

/// Policies that are tried in each run. Half of those made then lose their reviews.
pub const COUNT: usize = 40;

fn promotion(belief_id: &str, number: usize) -> Value {
    json!({
        "belief_id": belief_id, "decision": "reject", "target": TARGET,
        "subject": format!("policy {number}"), "predicate": "allowed", "value": false,
        "valid": { "from": "2026-01-01T00:00:00Z" }, "reason": "They only resell.",
    })
}

/// The belief's ID, through the reply to a recall.
async fn belief_id(server: &Server, workspace: usize, topic: usize) -> Result<String> {
    let body = json!({
        "scope": data::scope(workspace), "query": subject(topic), "campaign": area(topic),
        "include": ["beliefs"], "budgets": { "per_layer_limits": { "beliefs": 50 } },
    });
    let answer = recall(server, workspace, &body).await.ok_or("a recall failed")?;
    let wanted = subject(topic);
    let mut beliefs = list(&answer, "/layers/beliefs").iter();
    let found = beliefs
        .find(|belief| belief.get("subject").and_then(Value::as_str) == Some(wanted.as_str()));
    let id = found.and_then(|belief| belief.get("id")?.as_str());
    Ok(id.ok_or("a belief is missing")?.to_owned())
}

/// Tries to promote beliefs, erases all reviews of every other one, and looks for the
/// policies. Returns how many were not as they must be.
pub async fn count_wrong(server: &Server, known: &Known) -> Result<usize> {
    let mut wrong = 0;
    let step = known.len() / COUNT;
    for (number, ((workspace, topic), said)) in
        known.iter().step_by(step.max(1)).take(COUNT).enumerate()
    {
        let (workspace, topic) = (*workspace, *topic);
        let token = person(data::tenant(workspace));
        let id = belief_id(server, workspace, topic).await?;
        let made = server.post_as(&token, "/v1/beliefs/promote", &promotion(&id, number)).await?;
        let (approve, reject) = said.tally();
        let allowed = reject > approve;
        wrong += usize::from(made.status() != if allowed { 201 } else { 409 });
        let erased = number % 2 == 0;
        if erased {
            let body = json!({ "scope": data::scope(workspace), "event_ids": said.events });
            let done = server.post(workspace, "/v1/events/erase", &body).await?;
            wrong += usize::from(done.status() != 202);
        }
        let question = json!({ "scope": TARGET, "subject": format!("policy {number}") });
        let answer = server.post_as(&token, "/v1/facts/ask", &question).await?;
        let answer: Value = answer.json().await?;
        let claims = answer.get("claims").and_then(Value::as_array).ok_or("no claims")?;
        wrong += usize::from(claims.is_empty() == (allowed && !erased));
    }
    Ok(wrong)
}
