//! Remote surface over open [`Domain`](super::domain::Domain) instances.
//!
//! The library already validates schemas and persists through [`Facility`](super::domain::Facility).
//! This module exposes that state on the wire as `storageDomain.*`. A process with no open domains
//! still registers the methods and answers with empty lists or `domain-not-open`, rather than
//! inventing records.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::storage::domain::{Domain, DomainFailure};

/// Namespace these methods register under.
pub const NAMESPACE: &str = "storageDomain";

/// Open domains keyed by name.
#[derive(Default)]
pub struct DomainCatalog {
    domains: Mutex<BTreeMap<String, Domain>>,
}

impl DomainCatalog {
    /// An empty catalog: every mutating call reports `domain-not-open`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces one open domain.
    pub fn insert(&self, domain: Domain) {
        let name = domain.name().to_owned();
        self.lock().insert(name, domain);
    }

    /// Removes a domain by name.
    pub fn remove(&self, name: &str) -> Option<Domain> {
        self.lock().remove(name)
    }

    /// Names of every open domain, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Domain>> {
        self.domains
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Registers `storageDomain.listDomains|list|get|set|update|delete`.
pub fn register_storage_domain_methods(registry: &mut RemoteRegistry, catalog: &Arc<DomainCatalog>) {
    let listed = Arc::clone(catalog);
    registry.register(NAMESPACE, "listDomains", move |_call: RemoteCall| {
        let catalog = Arc::clone(&listed);
        Box::pin(async move {
            Ok(json!({
                "domains": catalog.names(),
            }))
        })
    });
    registry.declare(
        NAMESPACE,
        "listDomains",
        crate::guard::access::Declaration::read("storageDomain"),
    );

    let for_list = Arc::clone(catalog);
    registry.register(NAMESPACE, "list", move |call: RemoteCall| {
        let catalog = Arc::clone(&for_list);
        Box::pin(async move { list(&catalog, &call.args) })
    });
    registry.declare(
        NAMESPACE,
        "list",
        crate::guard::access::Declaration::read("storageDomain"),
    );

    let for_get = Arc::clone(catalog);
    registry.register(NAMESPACE, "get", move |call: RemoteCall| {
        let catalog = Arc::clone(&for_get);
        Box::pin(async move { get(&catalog, &call.args) })
    });
    registry.declare(
        NAMESPACE,
        "get",
        crate::guard::access::Declaration::read("storageDomain"),
    );

    let for_set = Arc::clone(catalog);
    registry.register(NAMESPACE, "set", move |call: RemoteCall| {
        let catalog = Arc::clone(&for_set);
        Box::pin(async move { set(&catalog, &call.args).await })
    });
    registry.declare(
        NAMESPACE,
        "set",
        crate::guard::access::Declaration::write("storageDomain"),
    );

    let for_update = Arc::clone(catalog);
    registry.register(NAMESPACE, "update", move |call: RemoteCall| {
        let catalog = Arc::clone(&for_update);
        Box::pin(async move { update(&catalog, &call.args).await })
    });
    registry.declare(
        NAMESPACE,
        "update",
        crate::guard::access::Declaration::write("storageDomain"),
    );

    let for_delete = Arc::clone(catalog);
    registry.register(NAMESPACE, "delete", move |call: RemoteCall| {
        let catalog = Arc::clone(&for_delete);
        Box::pin(async move { delete(&catalog, &call.args).await })
    });
    registry.declare(
        NAMESPACE,
        "delete",
        crate::guard::access::Declaration::write("storageDomain"),
    );
}

fn list(catalog: &DomainCatalog, args: &Value) -> Result<Value, RemoteError> {
    let domain_name = required(args, "list", "domain")?;
    let table_name = required(args, "list", "table")?;
    let domain = open_domain(catalog, &domain_name)?;
    let table = domain.table(&table_name).map_err(map_failure)?;
    let entries = table
        .entries()
        .map_err(map_failure)?
        .into_iter()
        .map(|(key, value)| json!({ "key": key, "value": value }))
        .collect::<Vec<_>>();
    Ok(json!({
        "domain": domain_name,
        "table": table_name,
        "entries": entries,
    }))
}

fn get(catalog: &DomainCatalog, args: &Value) -> Result<Value, RemoteError> {
    let domain_name = required(args, "get", "domain")?;
    let domain = open_domain(catalog, &domain_name)?;
    match args.get("table").and_then(Value::as_str) {
        Some(table_name) if !table_name.trim().is_empty() => {
            let key = required(args, "get", "key")?;
            let table = domain.table(table_name).map_err(map_failure)?;
            let value = table.get(&key).map_err(map_failure)?;
            Ok(json!({
                "domain": domain_name,
                "table": table_name,
                "key": key,
                "value": value,
            }))
        }
        _ => {
            let global = domain.global().map_err(map_failure)?;
            let value = global.get().map_err(map_failure)?;
            Ok(json!({
                "domain": domain_name,
                "global": true,
                "value": value,
            }))
        }
    }
}

async fn set(catalog: &DomainCatalog, args: &Value) -> Result<Value, RemoteError> {
    let domain_name = required(args, "set", "domain")?;
    let Some(value) = args.get("value").cloned() else {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "set".to_owned(),
            message: "set requires a `value` field".to_owned(),
        });
    };
    let domain = open_domain(catalog, &domain_name)?;
    match args.get("table").and_then(Value::as_str) {
        Some(table_name) if !table_name.trim().is_empty() => {
            let key = required(args, "set", "key")?;
            let table = domain.table(table_name).map_err(map_failure)?;
            table.put(&key, value).await.map_err(map_failure)?;
            Ok(json!({
                "domain": domain_name,
                "table": table_name,
                "key": key,
                "ok": true,
            }))
        }
        _ => {
            let global = domain.global().map_err(map_failure)?;
            global.set(value).await.map_err(map_failure)?;
            Ok(json!({
                "domain": domain_name,
                "global": true,
                "ok": true,
            }))
        }
    }
}

async fn update(catalog: &DomainCatalog, args: &Value) -> Result<Value, RemoteError> {
    let domain_name = required(args, "update", "domain")?;
    let table_name = required(args, "update", "table")?;
    let key = required(args, "update", "key")?;
    let Some(value) = args.get("value").cloned() else {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "update".to_owned(),
            message: "update requires a `value` field".to_owned(),
        });
    };
    let domain = open_domain(catalog, &domain_name)?;
    let table = domain.table(&table_name).map_err(map_failure)?;
    let written = table
        .update(&key, move |_| value)
        .await
        .map_err(map_failure)?;
    Ok(json!({
        "domain": domain_name,
        "table": table_name,
        "key": key,
        "value": written,
    }))
}

async fn delete(catalog: &DomainCatalog, args: &Value) -> Result<Value, RemoteError> {
    let domain_name = required(args, "delete", "domain")?;
    let table_name = required(args, "delete", "table")?;
    let key = required(args, "delete", "key")?;
    let domain = open_domain(catalog, &domain_name)?;
    let table = domain.table(&table_name).map_err(map_failure)?;
    let deleted = table.delete(&key).await.map_err(map_failure)?;
    Ok(json!({
        "domain": domain_name,
        "table": table_name,
        "key": key,
        "deleted": deleted,
    }))
}

fn open_domain(catalog: &DomainCatalog, name: &str) -> Result<Domain, RemoteError> {
    catalog.lock().get(name).cloned().ok_or_else(|| {
        RemoteError::Failed(format!(
            "domain-not-open: storageDomain has no open domain `{name}`"
        ))
    })
}

fn required(args: &Value, method: &str, field: &str) -> Result<String, RemoteError> {
    let Some(value) = args.get(field).and_then(Value::as_str) else {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty `{field}` string"),
        });
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty `{field}` string"),
        });
    }
    Ok(value.to_owned())
}

fn map_failure(failure: DomainFailure) -> RemoteError {
    RemoteError::Failed(format!("{}: {}", failure.code, failure.message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::remote::RemoteRegistry;

    fn call(args: Value) -> RemoteCall {
        RemoteCall {
            args,
            peer: "test".to_owned(),
        }
    }

    #[tokio::test]
    async fn an_empty_catalog_lists_no_domains_and_refuses_reads() {
        let catalog = Arc::new(DomainCatalog::new());
        let mut registry = RemoteRegistry::new();
        register_storage_domain_methods(&mut registry, &catalog);
        let listed = registry
            .dispatch(NAMESPACE, "listDomains", call(json!({})))
            .await
            .expect("list");
        assert_eq!(listed, json!({ "domains": [] }));
        let error = registry
            .dispatch(
                NAMESPACE,
                "get",
                call(json!({ "domain": "prefs", "table": "items", "key": "a" })),
            )
            .await
            .expect_err("closed");
        assert!(error.to_string().contains("domain-not-open"));
    }
}
