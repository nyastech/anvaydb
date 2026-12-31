//! Commands with which an operator gives and withdraws access. They are not part of the HTTP API:
//! only who can use the data directory can run them. See `docs/decisions/0019-managing-access.md`.

mod socket;
mod token;

use std::collections::BTreeSet;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Access, Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub use self::socket::{AccessSocket, ask_server};
pub use self::token::Token;

/// The demo profile sets the access of this one at each start.
pub const DEMO_TENANT: Uuid = Uuid::from_u128(0xde30);

/// What one command may grant or withdraw. All of it is one write.
const MAX_GRANTS: usize = 10_000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessCommand {
    List {
        tenant: Option<Uuid>,
    },
    NewTenant,
    Bootstrap {
        actor: Principal,
        scopes: Vec<ScopePath>,
        actions: Vec<Action>,
        token: Token,
    },
    Replace {
        tenant: Option<Uuid>,
        credential: String,
        until: Option<Timestamp>,
        token: Token,
    },
    Grant {
        tenant: Option<Uuid>,
        actor: Principal,
        scopes: Vec<ScopePath>,
        actions: Vec<Action>,
        until: Option<Timestamp>,
    },
    Withdraw {
        tenant: Option<Uuid>,
        actor: Principal,
        scopes: Vec<ScopePath>,
        actions: Vec<Action>,
    },
    Issue {
        tenant: Option<Uuid>,
        actor: Principal,
        until: Option<Timestamp>,
    },
    Revoke {
        tenant: Option<Uuid>,
        credential: String,
    },
    Remove {
        tenant: Option<Uuid>,
        actor: Principal,
    },
}

/// Why a command changed nothing, for whoever ran it.
type Refusal = String;

fn failed(error: StoreError) -> Refusal {
    match error {
        StoreError::Denied => "there is no such tenant, token, grant or actor".to_owned(),
        other => other.to_string(),
    }
}

/// The only tenant besides that of the demo, if none is named.
fn choose(store: &Store, wanted: Option<Uuid>) -> Result<Uuid, Refusal> {
    let mut tenants = store.tenants().map_err(failed)?;
    tenants.retain(|tenant| *tenant != DEMO_TENANT);
    match (wanted, tenants.as_slice()) {
        (Some(DEMO_TENANT), _) => {
            Err("the demo profile sets the access of the demo tenant at each start".to_owned())
        }
        (Some(wanted), tenants) if tenants.contains(&wanted) => Ok(wanted),
        (Some(_), _) => Err("the store has no such tenant".to_owned()),
        (None, [only]) => Ok(*only),
        (None, []) => Err("the store has no tenant yet; make one with new-tenant".to_owned()),
        (None, several) => {
            let ids: Vec<_> = several.iter().map(Uuid::to_string).collect();
            Err(format!("name one of the tenants with --tenant: {}", ids.join(", ")))
        }
    }
}

fn time(at: Option<Timestamp>) -> Option<String> {
    at.and_then(|at| at.to_rfc3339().ok())
}

fn check_end(until: Option<Timestamp>, now: Timestamp) -> Result<(), Refusal> {
    match until {
        Some(until) if until <= now => Err("this time has passed".to_owned()),
        // A list would show it as if there were no end.
        Some(until) if until.to_rfc3339().is_err() => Err("this time is too late".to_owned()),
        _ => Ok(()),
    }
}

fn list(access: &Access) -> Value {
    let Access { tenant, credentials, grants } = access;
    let credentials = credentials.iter().map(|each| {
        json!({
            "credential": each.id, "actor": each.principal, "until": time(each.expires_at),
            "withdrawn": each.revoked,
        })
    });
    let grants = grants.iter().map(|each| {
        json!({
            "actor": each.principal, "scope": each.scope, "action": each.action,
            "until": time(each.expires_at), "withdrawn": each.revoked,
        })
    });
    json!({
        "tenant": tenant, "demo": *tenant == DEMO_TENANT,
        "credentials": credentials.collect::<Vec<_>>(), "grants": grants.collect::<Vec<_>>(),
    })
}

fn list_all(store: &Store, wanted: Option<Uuid>) -> Result<Value, Refusal> {
    let access = store.access(wanted).map_err(failed)?;
    if wanted.is_some() && access.is_empty() {
        return Err("the store has no such tenant".to_owned());
    }
    Ok(json!({ "tenants": access.iter().map(list).collect::<Vec<_>>() }))
}

fn grants(
    actor: &Principal, places: BTreeSet<(ScopePath, Action)>, until: Option<Timestamp>,
) -> Vec<Grant> {
    let grant = |(scope, action)| {
        let principal = actor.clone();
        Grant { principal, scope, action, expires_at: until, revoked: false }
    };
    places.into_iter().map(grant).collect()
}

/// The first access of a new store, with a token that is not shown again.
fn bootstrap(
    store: &Store, actor: &Principal, places: BTreeSet<(ScopePath, Action)>, token: &Token,
) -> Result<Value, Refusal> {
    let grants = grants(actor, places, None);
    let tenant = store.bootstrap(actor, token.reveal(), &grants).map_err(|error| match error {
        StoreError::Denied => "the store has access already that is not exactly this, or \
                 the token was withdrawn"
            .to_owned(),
        other => failed(other),
    })?;
    Ok(json!({ "tenant": tenant, "actor": actor, "credential": token.id() }))
}

fn replace(
    store: &Store, tenant: Uuid, old: &str, token: &Token, until: Option<Timestamp>, now: Timestamp,
) -> Result<Value, Refusal> {
    check_end(until, now)?;
    let replaced = store.replace_credential(tenant, old, token.reveal(), until, now);
    let actor = replaced.map_err(|error| match error {
        StoreError::Denied => "there is no working token with this name, or the new one was used \
             before or has ended"
            .to_owned(),
        other => failed(other),
    })?;
    Ok(json!({ "tenant": tenant, "actor": actor, "credential": token.id(), "replaces": old }))
}

fn grant(
    store: &Store, tenant: Uuid, actor: &Principal, places: BTreeSet<(ScopePath, Action)>,
    until: Option<Timestamp>,
) -> Result<Value, Refusal> {
    let grants = grants(actor, places, until);
    store.put_grants(tenant, &grants).map_err(failed)?;
    Ok(json!({ "tenant": tenant, "actor": actor, "granted": grants.len() }))
}

/// Makes a token. Only its hash is stored, so this is the only time that it can be seen.
fn issue(
    store: &Store, tenant: Uuid, actor: &Principal, until: Option<Timestamp>, now: Timestamp,
) -> Result<Value, Refusal> {
    check_end(until, now)?;
    let mut random = [[0; 16]; 2];
    for half in &mut random {
        getrandom::fill(half).map_err(|_| "the system has no random numbers".to_owned())?;
    }
    let [first, second] = random.map(u128::from_ne_bytes);
    // The prefix lets tools that look for secrets in files find it.
    let token = format!("anvay_{first:032x}{second:032x}");
    store.issue_credential(tenant, actor, &token, until, now).map_err(|error| match error {
        // A token without a grant is of no use, and most likely the name is wrong.
        StoreError::Denied => {
            "this actor has no grant; make one first, or check the name".to_owned()
        }
        other => failed(other),
    })?;
    let id = Store::credential_id(&token);
    Ok(json!({
        "tenant": tenant, "actor": actor, "credential": id, "until": time(until), "token": token,
    }))
}

/// Each action in each scope, once.
fn places(
    scopes: Vec<ScopePath>, actions: Vec<Action>,
) -> Result<BTreeSet<(ScopePath, Action)>, Refusal> {
    // First, or a short command with many repetitions could fill the memory of the server.
    let scopes: BTreeSet<_> = scopes.into_iter().collect();
    let actions: BTreeSet<_> = actions.into_iter().collect();
    // Otherwise a withdrawal that names nothing would look done.
    if scopes.is_empty() || actions.is_empty() {
        return Err("name at least one scope and one action".to_owned());
    }
    if scopes.len().saturating_mul(actions.len()) > MAX_GRANTS {
        return Err(format!("one command can change at most {MAX_GRANTS} grants"));
    }
    let pairs = |scope: ScopePath| actions.iter().map(move |action| (scope.clone(), *action));
    Ok(scopes.into_iter().flat_map(pairs).collect())
}

/// How many changes a restore would not know yet, if this store has backups. It never fails,
/// since the command itself is done.
fn pending(store: &Store) -> Value {
    if !store.expects_stored() {
        return Value::Null;
    }
    store.pending_control().map_or_else(|_| json!("unknown"), |pending| json!(pending.changes))
}

/// Runs one command. A change is durable once this returns, and holds for the next request.
///
/// # Errors
/// Fails with the reason, in which case nothing has changed, unless the disk failed.
pub fn run_access_command(
    store: &Store, command: AccessCommand, now: Timestamp,
) -> Result<Value, String> {
    let mut done = run(store, command, now)?;
    if let Some(answer) = done.as_object_mut() {
        answer.insert("pending".to_owned(), pending(store));
    }
    Ok(done)
}

fn run(store: &Store, command: AccessCommand, now: Timestamp) -> Result<Value, String> {
    let chosen = |tenant| choose(store, tenant);
    match command {
        AccessCommand::List { tenant } => list_all(store, tenant),
        AccessCommand::NewTenant => Ok(json!({ "tenant": store.create_tenant().map_err(failed)? })),
        AccessCommand::Bootstrap { actor, scopes, actions, token } => {
            bootstrap(store, &actor, places(scopes, actions)?, &token)
        }
        AccessCommand::Replace { tenant, credential, until, token } => {
            replace(store, chosen(tenant)?, &credential, &token, until, now)
        }
        AccessCommand::Grant { tenant, actor, scopes, actions, until } => {
            check_end(until, now)?;
            grant(store, chosen(tenant)?, &actor, places(scopes, actions)?, until)
        }
        AccessCommand::Withdraw { tenant, actor, scopes, actions } => {
            let tenant = chosen(tenant)?;
            let places = places(scopes, actions)?;
            store.withdraw_grants(tenant, &actor, &places).map_err(failed)?;
            Ok(json!({ "tenant": tenant, "actor": actor, "withdrawn": true }))
        }
        AccessCommand::Issue { tenant, actor, until } => {
            issue(store, chosen(tenant)?, &actor, until, now)
        }
        AccessCommand::Revoke { tenant, credential } => {
            let tenant = chosen(tenant)?;
            store.withdraw_credential(tenant, &credential).map_err(failed)?;
            Ok(json!({ "tenant": tenant, "credential": credential, "withdrawn": true }))
        }
        AccessCommand::Remove { tenant, actor } => {
            let tenant = chosen(tenant)?;
            let removed = store.remove_principal(tenant, &actor, now).map_err(failed)?;
            Ok(json!({
                "tenant": tenant, "actor": actor, "credentials_withdrawn": removed.credentials,
                "grants_withdrawn": removed.grants,
            }))
        }
    }
}
