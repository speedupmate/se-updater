use crate::error::{Error, Result};
use crate::recurring::{
    RecurringAction, RecurringHandler, RecurringKind, RecurringPlan, RecurringProfileMode,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

const RECURRING_EXECUTOR_PHP: &str = include_str!("../php/recurring_executor.php");

const MESSAGE_QUEUE_EXECUTOR_PHP: &str = include_str!("../php/message_queue_executor.php");

/// Magento-owned handlers the PHP bridge may execute when their predicate cannot prove clean.
/// The bridge receives exactly one allowlist, built by `bridge_allowlist_payload`: these
/// entries plus handlers whose certified profile has mode `bridge_execute`.
const BRIDGE_ALLOWLIST: &[(&str, RecurringKind, &str)] = &[
    (
        "Magento_Theme",
        RecurringKind::Data,
        "Magento\\Theme\\Setup\\RecurringData",
    ),
    (
        "Magento_Indexer",
        RecurringKind::Schema,
        "Magento\\Indexer\\Setup\\Recurring",
    ),
    (
        "Magento_ConfigurableSampleData",
        RecurringKind::Data,
        "Magento\\ConfigurableSampleData\\Setup\\RecurringData",
    ),
    (
        "Magento_MessageQueue",
        RecurringKind::Schema,
        "Magento\\MessageQueue\\Setup\\Recurring",
    ),
];

fn kind_name(kind: RecurringKind) -> &'static str {
    match kind {
        RecurringKind::Schema => "schema",
        RecurringKind::Data => "data",
    }
}

/// The single bridge allowlist (class name -> kind): built-in entries plus the given handlers
/// whose profile (loaded and validated by se-updater, not taken from PHP) is `bridge_execute`.
fn bridge_allowlist_payload(handlers: &[&RecurringHandler]) -> Result<String> {
    let mut map = BRIDGE_ALLOWLIST
        .iter()
        .map(|(_, kind, class_name)| {
            (
                (*class_name).to_string(),
                serde_json::Value::from(kind_name(*kind)),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    for handler in handlers {
        if handler
            .profile
            .as_ref()
            .is_some_and(|profile| profile.mode == RecurringProfileMode::BridgeExecute)
        {
            map.insert(
                handler.class_name.clone(),
                serde_json::Value::from(kind_name(handler.kind)),
            );
        }
    }
    Ok(serde_json::to_string(&map)?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringExecutorResult {
    pub schema_version: u32,
    pub dry_run: bool,
    pub executed: Vec<RecurringExecutedHandler>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringExecutedHandler {
    pub module: String,
    pub kind: RecurringKind,
    pub class_name: String,
    pub dry_run: bool,
    pub elapsed_ms: u128,
}

pub fn has_handlers_to_execute(plan: &RecurringPlan) -> bool {
    plan.handlers
        .iter()
        .any(|handler| handler.action == RecurringAction::RequiresNative)
}

pub fn can_execute_plan(plan: &RecurringPlan) -> bool {
    plan.handlers.iter().all(|handler| match handler.action {
        RecurringAction::PredicateSkip => true,
        RecurringAction::RequiresNative => is_supported(handler),
        RecurringAction::Unknown => false,
    })
}

pub fn execute_recurring_handlers(
    root: &Path,
    plan: &RecurringPlan,
) -> Result<RecurringExecutorResult> {
    let handlers: Vec<&RecurringHandler> = plan
        .handlers
        .iter()
        .filter(|handler| handler.action == RecurringAction::RequiresNative)
        .collect();
    if handlers.is_empty() {
        return Ok(RecurringExecutorResult {
            schema_version: 1,
            dry_run: false,
            executed: Vec::new(),
        });
    }
    if handlers.iter().any(|handler| !is_supported(handler)) {
        let unsupported = handlers
            .iter()
            .find(|handler| !is_supported(handler))
            .expect("unsupported handler exists");
        return Err(Error::RecurringExecutorUnsupported(format!(
            "{} {:?}",
            unsupported.module, unsupported.kind
        )));
    }

    let payload = serde_json::to_string(&handlers)?;
    let script = executor_script_for_handlers(&handlers);
    let allowlist = bridge_allowlist_payload(&handlers)?;
    let output = crate::php::run(
        root,
        crate::php::PhpRun {
            script,
            // The message-queue executor opens the DB itself; the bridge bootstraps Magento.
            with_connect: script == MESSAGE_QUEUE_EXECUTOR_PHP,
            display_errors_stderr: true,
            env: &[("SE_UPDATER_ROOT", &root.to_string_lossy())],
            payloads: &[
                ("SE_UPDATER_RECURRING_HANDLERS", &payload),
                ("SE_UPDATER_BRIDGE_ALLOWLIST", &allowlist),
            ],
        },
    )
    .map_err(Error::RecurringExecutorStart)?;

    if !output.status.success() {
        return Err(Error::RecurringExecutorExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(serde_json::from_slice::<RecurringExecutorResult>(
        &output.stdout,
    )?)
}

fn executor_script_for_handlers(handlers: &[&RecurringHandler]) -> &'static str {
    if handlers
        .iter()
        .all(|handler| is_message_queue_handler(handler))
    {
        MESSAGE_QUEUE_EXECUTOR_PHP
    } else {
        RECURRING_EXECUTOR_PHP
    }
}

fn is_message_queue_handler(handler: &RecurringHandler) -> bool {
    handler.module == "Magento_MessageQueue"
        && handler.kind == RecurringKind::Schema
        && handler
            .profile
            .as_ref()
            .is_some_and(|profile| profile.mode == RecurringProfileMode::MessageQueuePoisonPillSql)
}

fn is_supported(handler: &RecurringHandler) -> bool {
    BRIDGE_ALLOWLIST.iter().any(|(module, kind, class_name)| {
        handler.module == *module && handler.kind == *kind && handler.class_name == *class_name
    }) || handler.profile.as_ref().is_some_and(|profile| {
        matches!(
            profile.mode,
            RecurringProfileMode::BridgeExecute | RecurringProfileMode::MessageQueuePoisonPillSql
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_is_executable_when_all_required_handlers_are_supported() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![message_queue_handler(RecurringAction::RequiresNative)],
            summary: Default::default(),
        };

        assert!(can_execute_plan(&plan));
        assert!(has_handlers_to_execute(&plan));
    }

    #[test]
    fn plan_is_not_executable_when_unknown_handler_remains() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![handler(
                "Vendor_Module",
                RecurringKind::Data,
                RecurringAction::Unknown,
            )],
            summary: Default::default(),
        };

        assert!(!can_execute_plan(&plan));
    }

    #[test]
    fn plan_is_executable_when_third_party_profile_allows_bridge() {
        let mut handler = handler(
            "Vendor_Module",
            RecurringKind::Data,
            RecurringAction::RequiresNative,
        );
        handler.profile = Some(crate::recurring::RecurringHandlerProfile {
            name: "vendor-module".to_string(),
            path: "rust/se-updater/profiles/recurring/vendor-module.json".to_string(),
            mode: RecurringProfileMode::BridgeExecute,
            package: None,
        });
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 1,
            handlers: vec![handler],
            summary: Default::default(),
        };

        assert!(can_execute_plan(&plan));
    }

    #[test]
    fn bridge_allowlist_payload_matches_rust_allowlist() {
        let payload: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&bridge_allowlist_payload(&[]).expect("payload")).expect("json");

        assert_eq!(payload.len(), BRIDGE_ALLOWLIST.len());
        for (_, kind, class_name) in BRIDGE_ALLOWLIST {
            let expected = match kind {
                RecurringKind::Schema => "schema",
                RecurringKind::Data => "data",
            };
            assert_eq!(
                payload.get(*class_name).and_then(|v| v.as_str()),
                Some(expected)
            );
        }
        assert!(payload.contains_key("Magento\\Indexer\\Setup\\Recurring"));
    }

    #[test]
    fn allowlisted_module_with_unexpected_class_is_not_supported() {
        let mut indexer = handler(
            "Magento_Indexer",
            RecurringKind::Schema,
            RecurringAction::RequiresNative,
        );
        assert!(is_supported(&indexer));

        indexer.class_name = "Vendor\\Override\\Recurring".to_string();
        assert!(!is_supported(&indexer));
    }

    #[test]
    fn unsupported_handler_is_rejected_before_php_runs() {
        let plan = RecurringPlan {
            schema_version: 1,
            captured_at_unix: 1,
            enabled_modules: 2,
            handlers: vec![
                handler(
                    "Magento_Indexer",
                    RecurringKind::Schema,
                    RecurringAction::RequiresNative,
                ),
                handler(
                    "Vendor_Module",
                    RecurringKind::Data,
                    RecurringAction::RequiresNative,
                ),
            ],
            summary: Default::default(),
        };

        // A nonexistent root proves no PHP process is needed to reject the plan.
        let error = execute_recurring_handlers(Path::new("/nonexistent"), &plan)
            .expect_err("unsupported handler");
        assert!(matches!(error, Error::RecurringExecutorUnsupported(_)));
        assert!(error.to_string().contains("Vendor_Module"));
    }

    #[test]
    fn message_queue_only_plan_uses_direct_executor_script() {
        let message_queue = message_queue_handler(RecurringAction::RequiresNative);
        let handlers = vec![&message_queue];

        assert!(is_message_queue_handler(&message_queue));
        assert_eq!(
            executor_script_for_handlers(&handlers),
            MESSAGE_QUEUE_EXECUTOR_PHP
        );
    }

    #[test]
    fn mixed_plan_uses_magento_bridge_executor_script() {
        let message_queue = message_queue_handler(RecurringAction::RequiresNative);
        let theme = handler(
            "Magento_Theme",
            RecurringKind::Data,
            RecurringAction::RequiresNative,
        );
        let handlers = vec![&message_queue, &theme];

        assert_eq!(
            executor_script_for_handlers(&handlers),
            RECURRING_EXECUTOR_PHP
        );
    }

    fn handler(module: &str, kind: RecurringKind, action: RecurringAction) -> RecurringHandler {
        RecurringHandler {
            module: module.to_string(),
            kind,
            class_name: format!(
                "{}\\Setup\\{}",
                module.replace('_', "\\"),
                match kind {
                    RecurringKind::Schema => "Recurring",
                    RecurringKind::Data => "RecurringData",
                }
            ),
            path: format!("vendor/{module}/Setup/Recurring.php"),
            action,
            predicate: None,
            reason: "test".to_string(),
            classification_elapsed_ms: None,
            profile: None,
        }
    }

    fn message_queue_handler(action: RecurringAction) -> RecurringHandler {
        let mut handler = handler("Magento_MessageQueue", RecurringKind::Schema, action);
        handler.profile = Some(crate::recurring::RecurringHandlerProfile {
            name: "magento-message-queue-recurring".to_string(),
            path: "rust/se-updater/profiles/builtin/recurring/magento-message-queue.json"
                .to_string(),
            mode: RecurringProfileMode::MessageQueuePoisonPillSql,
            package: None,
        });
        handler
    }

    /// Message-queue executor against a real MySQL (skipped without SE_UPDATER_TEST_DB_HOST):
    /// inserts the poison-pill version, then updates it.
    #[test]
    #[ignore = "MySQL-backed: run `make test-db`"]
    fn message_queue_executor_writes_poison_pill_version() {
        let db = crate::test_db::test_db();
        let mut fixture = db.fixture(false);
        fixture.create_table("queue_poison_pill", "version VARCHAR(255) NOT NULL");
        let handler: RecurringHandler = serde_json::from_value(serde_json::json!({
            "module": "Magento_MessageQueue",
            "kind": "schema",
            "class_name": "Magento\\MessageQueue\\Setup\\Recurring",
            "path": "vendor/magento/module-message-queue/Setup/Recurring.php",
            "action": "requires_native",
            "predicate": null,
            "reason": "test",
            "profile": {
                "name": "magento-message-queue",
                "path": "profiles/builtin/recurring/test.json",
                "mode": "message_queue_poison_pill_sql"
            }
        }))
        .expect("handler");
        let plan = RecurringPlan {
            schema_version: crate::recurring::RECURRING_PLAN_SCHEMA_VERSION,
            captured_at_unix: 0,
            enabled_modules: 1,
            handlers: vec![handler],
            summary: Default::default(),
        };

        let result = execute_recurring_handlers(&fixture.root(), &plan).expect("executor");
        assert_eq!(result.executed.len(), 1);
        let first = fixture.query_json(&[], Some("SELECT version FROM {p}queue_poison_pill"));
        assert_eq!(first.as_array().map(Vec::len), Some(1));

        execute_recurring_handlers(&fixture.root(), &plan).expect("executor");
        let second = fixture.query_json(&[], Some("SELECT version FROM {p}queue_poison_pill"));
        assert_eq!(
            second.as_array().map(Vec::len),
            Some(1),
            "updated, not inserted again"
        );
        assert_ne!(first[0]["version"], second[0]["version"]);
    }

    #[test]
    fn bridge_execute_profiles_join_the_single_allowlist() {
        let handler = |class_name: &str, mode: &str| -> RecurringHandler {
            serde_json::from_value(serde_json::json!({
                "module": "Vendor_Module",
                "kind": "data",
                "class_name": class_name,
                "path": "x",
                "action": "requires_native",
                "predicate": null,
                "reason": "test",
                "profile": { "name": "p", "path": "embedded:x.json", "mode": mode }
            }))
            .expect("handler")
        };
        let bridged = handler("Vendor\\Module\\Setup\\RecurringData", "bridge_execute");
        let other = handler(
            "Vendor\\Other\\Setup\\RecurringData",
            "config_fanout_equals",
        );

        let payload: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&bridge_allowlist_payload(&[&bridged, &other]).expect("payload"))
                .expect("json");

        assert_eq!(payload.len(), BRIDGE_ALLOWLIST.len() + 1);
        assert_eq!(
            payload
                .get("Vendor\\Module\\Setup\\RecurringData")
                .and_then(|v| v.as_str()),
            Some("data")
        );
        assert!(!payload.contains_key("Vendor\\Other\\Setup\\RecurringData"));
    }
}
