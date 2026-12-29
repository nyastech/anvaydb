//! Commands with which an operator gives and withdraws access. They are not part of the HTTP API:
//! only who can use the data directory can run them. See `docs/decisions/0019-managing-access.md`.

mod socket;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub use self::socket::{AccessSocket, ask_server};

/// The demo profile sets the access of this one at each start.
pub const DEMO_TENANT: Uuid = Uuid::from_u128(0xde30);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessCommand {
    List {
        tenant: Option<Uuid>,
    },
    NewTenant,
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
    let has_passed = until.is_some_and(|until| until <= now);
    if has_passed { Err("this time has passed".to_owned()) } else { Ok(()) }
}

fn list(store: &Store, tenant: Uuid) -> Result<Value, Refusal> {
    let credentials = store.credentials(tenant).map_err(failed)?;
    let grants = store.grants(tenant).map_err(failed)?;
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
    Ok(json!({
        "tenant": tenant, "demo": tenant == DEMO_TENANT,
        "credentials": credentials.collect::<Vec<_>>(), "grants": grants.collect::<Vec<_>>(),
    }))
}

fn list_all(store: &Store, wanted: Option<Uuid>) -> Result<Value, Refusal> {
    let mut tenants = store.tenants().map_err(failed)?;
    tenants.retain(|tenant| wanted.is_none_or(|wanted| *tenant == wanted));
    if wanted.is_some() && tenants.is_empty() {
        return Err("the store has no such tenant".to_owned());
    }
    let tenants = tenants.into_iter().map(|tenant| list(store, tenant));
    Ok(json!({ "tenants": tenants.collect::<Result<Vec<_>, _>>()? }))
}

/// Makes a token. Only its hash is stored, so this is the only time that it can be seen.
fn issue(
    store: &Store, tenant: Uuid, actor: &Principal, until: Option<Timestamp>, now: Timestamp,
) -> Result<Value, Refusal> {
    check_end(until, now)?;
    let grants = store.grants(tenant).map_err(failed)?;
    let is_live = |grant: &Grant| {
        grant.principal == *actor
            && !grant.revoked
            && grant.expires_at.is_none_or(|expiry| now < expiry)
    };
    // A token without any is of no use, and most likely the name is wrong.
    if !grants.iter().any(is_live) {
        return Err("this actor has no grant; make one first, or check the name".to_owned());
    }
    let mut random = [[0; 16]; 2];
    for half in &mut random {
        getrandom::fill(half).map_err(|_| "the system has no random numbers".to_owned())?;
    }
    let [first, second] = random.map(u128::from_ne_bytes);
    // The prefix lets tools that look for secrets in files find it.
    let token = format!("anvay_{first:032x}{second:032x}");
    store.add_credential(tenant, actor, &token, until).map_err(failed)?;
    let id = Store::credential_id(&token);
    Ok(json!({
        "tenant": tenant, "actor": actor, "credential": id, "until": time(until), "token": token,
    }))
}

/// One for each action in each scope.
fn grants(
    actor: &Principal, scopes: &[ScopePath], actions: &[Action], until: Option<Timestamp>,
) -> Vec<Grant> {
    let grant = |scope: &ScopePath, action| Grant {
        principal: actor.clone(),
        scope: scope.clone(),
        action,
        expires_at: until,
        revoked: false,
    };
    scopes.iter().flat_map(|scope| actions.iter().map(move |each| grant(scope, *each))).collect()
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
        AccessCommand::Grant { tenant, actor, scopes, actions, until } => {
            let tenant = chosen(tenant)?;
            check_end(until, now)?;
            let grants = grants(&actor, &scopes, &actions, until);
            store.put_grants(tenant, &grants).map_err(failed)?;
            Ok(json!({ "tenant": tenant, "actor": actor, "granted": grants.len() }))
        }
        AccessCommand::Withdraw { tenant, actor, scopes, actions } => {
            let tenant = chosen(tenant)?;
            store.withdraw_grants(tenant, &actor, &scopes, &actions).map_err(failed)?;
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
            let removed = store.remove_principal(tenant, &actor).map_err(failed)?;
            Ok(json!({
                "tenant": tenant, "actor": actor, "credentials_withdrawn": removed.credentials,
                "grants_withdrawn": removed.grants,
            }))
        }
    }
}
