use crate::error::{Error, Result};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

pub const RECURRING_PLAN_SCHEMA_VERSION: u32 = 1;

const RECURRING_PLAN_PHP: &str = r#"
function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

function se_updater_quote_identifier(string $identifier): string {
    if (!preg_match('/^[A-Za-z0-9_]+$/', $identifier)) {
        se_updater_fail('unsafe table identifier: ' . $identifier, 20);
    }
    return '`' . str_replace('`', '``', $identifier) . '`';
}

function se_updater_table(string $prefix, string $name): string {
    return se_updater_quote_identifier($prefix . $name);
}

function se_updater_table_exists(PDO $pdo, string $prefix, string $name): bool {
    $stmt = $pdo->prepare('SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?');
    $stmt->execute([$prefix . $name]);
    return (bool)$stmt->fetchColumn();
}

function se_updater_physical_table_exists(PDO $pdo, string $name): bool {
    $stmt = $pdo->prepare('SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?');
    $stmt->execute([$name]);
    return (bool)$stmt->fetchColumn();
}

function se_updater_column_is_primary(PDO $pdo, string $prefix, string $table, string $column): bool {
    $stmt = $pdo->prepare('SELECT COLUMN_KEY FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?');
    $stmt->execute([$prefix . $table, $column]);
    return (string)$stmt->fetchColumn() === 'PRI';
}

function se_updater_fk_exists(PDO $pdo, string $prefix, string $externalTable, string $externalColumn, string $entityTable, string $entityColumn): bool {
    $stmt = $pdo->prepare(
        'SELECT COUNT(*) FROM information_schema.key_column_usage '
        . 'WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ? '
        . 'AND referenced_table_name = ? AND referenced_column_name = ?'
    );
    $stmt->execute([$prefix . $externalTable, $externalColumn, $prefix . $entityTable, $entityColumn]);
    return (int)$stmt->fetchColumn() > 0;
}

function se_updater_external_fk_predicate(PDO $pdo, string $prefix, ?object $objectManager, array $groups): array {
    $predicate = 'external_fk_constraints_exist';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for metadata lookup',
        ];
    }

    try {
        $metadataPool = $objectManager->get(\Magento\Framework\EntityManager\MetadataPool::class);
        $checked = [];
        foreach ($groups as $group) {
            $metadata = $metadataPool->getMetadata($group['entity']);
            $entityTable = $metadata->getEntityTable();
            $entityColumn = $metadata->getIdentifierField();
            if (!se_updater_table_exists($pdo, $prefix, $entityTable)) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'entity table is missing: ' . $entityTable,
                ];
            }
            if (!se_updater_column_is_primary($pdo, $prefix, $entityTable, $entityColumn)) {
                return [
                    'action' => 'unknown',
                    'predicate' => $predicate,
                    'reason' => 'external FK fanout for non-primary entity identifier is not certified: ' . $entityTable . '.' . $entityColumn,
                ];
            }
            foreach ($group['relations'] as $relation) {
                [$externalTable, $externalColumn] = $relation;
                if (!se_updater_table_exists($pdo, $prefix, $externalTable)) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'external table is missing: ' . $externalTable,
                    ];
                }
                if (!se_updater_fk_exists($pdo, $prefix, $externalTable, $externalColumn, $entityTable, $entityColumn)) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'missing FK ' . $externalTable . '.' . $externalColumn . ' -> ' . $entityTable . '.' . $entityColumn,
                    ];
                }
                $checked[] = $externalTable . '.' . $externalColumn . ' -> ' . $entityTable . '.' . $entityColumn;
            }
        }

        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => count($checked) . ' external FK constraints already exist',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'external FK predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_amqp_topology_predicate(?object $objectManager): array {
    $predicate = 'no_amqp_topology_resources';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for AMQP topology lookup',
        ];
    }

    try {
        $topologyConfig = $objectManager->get(
            \Magento\Framework\MessageQueue\Topology\ConfigInterface::class
        );
        $connectionTypeResolver = $objectManager->get(
            \Magento\Framework\Amqp\ConnectionTypeResolver::class
        );
        $amqpResources = 0;
        foreach ($topologyConfig->getQueues() as $queue) {
            if ($connectionTypeResolver->getConnectionType($queue->getConnection()) === 'amqp') {
                $amqpResources++;
            }
        }
        foreach ($topologyConfig->getExchanges() as $exchange) {
            if ($connectionTypeResolver->getConnectionType($exchange->getConnection()) === 'amqp') {
                $amqpResources++;
            }
        }
        if ($amqpResources === 0) {
            return [
                'action' => 'predicate_skip',
                'predicate' => $predicate,
                'reason' => 'no AMQP queue or exchange topology resources target an AMQP connection',
            ];
        }
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => $amqpResources . ' AMQP topology resources require native broker installation attempt',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'AMQP topology predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_integration_predicate(?object $objectManager): array {
    $predicate = 'no_config_based_integrations';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for integration config lookup',
        ];
    }

    try {
        $integrationConfig = $objectManager->get(\Magento\Integration\Model\ConsolidatedConfig::class);
        $integrations = $integrationConfig->getIntegrations();
        if (empty($integrations)) {
            return [
                'action' => 'predicate_skip',
                'predicate' => $predicate,
                'reason' => 'no config-based integrations are declared',
            ];
        }
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => count($integrations) . ' config-based integrations require native processing',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'integration config predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_data_exporter_predicate(?object $objectManager): array {
    $predicate = 'data_exporter_feed_indexers_scheduled';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for data exporter indexer lookup',
        ];
    }

    try {
        $indexerCollection = $objectManager->get(\Magento\Indexer\Model\Indexer\Collection::class);
        $actionFactory = $objectManager->get(\Magento\Framework\Indexer\ActionFactory::class);
        $feedIndexers = 0;
        $notScheduled = [];
        foreach ($indexerCollection->getItems() as $indexer) {
            try {
                $indexerAction = $actionFactory->create($indexer->getActionClass());
            } catch (Throwable $e) {
                continue;
            }
            if ($indexerAction instanceof \Magento\DataExporter\Model\Indexer\FeedIndexer) {
                $feedIndexers++;
                if ($indexer->isScheduled() === false) {
                    $notScheduled[] = $indexer->getId();
                }
            }
        }
        if (!empty($notScheduled)) {
            return [
                'action' => 'requires_native',
                'predicate' => $predicate,
                'reason' => 'feed indexers not scheduled: ' . implode(', ', array_slice($notScheduled, 0, 10)),
            ];
        }
        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => $feedIndexers . ' data exporter feed indexers are already scheduled',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'data exporter predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_trigger_statements(array $statements): array {
    if (empty($statements)) {
        return [];
    }

    $first = array_shift($statements);
    $result = [];
    if (str_contains($first, 'SET')) {
        foreach (explode(PHP_EOL, $first) as $statement) {
            $statement = trim($statement);
            if ($statement !== '') {
                $result[] = $statement;
            }
        }
    } else {
        $result[] = $first;
    }

    foreach ($statements as $statement) {
        $statement = trim($statement);
        if ($statement !== '') {
            $result[] = $statement;
        }
    }

    return $result;
}

function se_updater_indexer_predicate(PDO $pdo, string $prefix, ?object $objectManager): array {
    $predicate = 'indexer_state_hashes_and_mview_triggers_match';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for indexer and mview config lookup',
        ];
    }
    if (!se_updater_table_exists($pdo, $prefix, 'indexer_state')) {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'indexer_state table is missing',
        ];
    }
    if (!se_updater_table_exists($pdo, $prefix, 'mview_state')) {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'mview_state table is missing',
        ];
    }

    try {
        $indexerConfig = $objectManager->get(\Magento\Framework\Indexer\ConfigInterface::class);
        $encryptor = $objectManager->get(\Magento\Framework\Encryption\EncryptorInterface::class);
        $encoder = $objectManager->get(\Magento\Framework\Json\EncoderInterface::class);
        $indexerFactory = $objectManager->get(\Magento\Framework\Indexer\IndexerInterfaceFactory::class);
        $resource = $objectManager->get(\Magento\Framework\App\ResourceConnection::class);

        $indexers = $indexerConfig->getIndexers();
        $checkedIndexers = 0;
        $checkedTriggers = 0;
        foreach ($indexers as $indexerId => $config) {
            $stmt = $pdo->prepare(
                'SELECT hash_config FROM ' . se_updater_table($prefix, 'indexer_state') . ' WHERE indexer_id = ?'
            );
            $stmt->execute([$indexerId]);
            $hashConfig = $stmt->fetchColumn();
            if ($hashConfig === false) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'indexer state is missing for ' . $indexerId,
                ];
            }

            $expectedHashConfig = $encryptor->hash(
                $encoder->encode($config),
                \Magento\Framework\Encryption\Encryptor::HASH_VERSION_MD5
            );
            if ((string)$hashConfig !== (string)$expectedHashConfig) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'indexer hash_config differs for ' . $indexerId,
                ];
            }

            $indexer = $indexerFactory->create()->load($indexerId);
            $checkedIndexers++;
            if (!$indexer->isScheduled()) {
                continue;
            }

            $view = $indexer->getView();
            $changelogTable = $resource->getTableName($view->getChangelog()->getName());
            if (!se_updater_physical_table_exists($pdo, $changelogTable)) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'mview changelog table is missing: ' . $changelogTable,
                ];
            }

            foreach ($view->getSubscriptions() as $subscriptionConfig) {
                $subscription = $view->initSubscriptionInstance($subscriptionConfig);
                if (!$subscription instanceof \Magento\Framework\Mview\View\SubscriptionTriggersInterface) {
                    return [
                        'action' => 'unknown',
                        'predicate' => $predicate,
                        'reason' => 'mview subscription cannot expose expected triggers for ' . $view->getId(),
                    ];
                }
                $expectedTriggers = $subscription->create(false)->getTriggers();
                foreach ($expectedTriggers as $trigger) {
                    $stmt = $pdo->prepare(
                        'SELECT ACTION_STATEMENT FROM information_schema.TRIGGERS '
                        . 'WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME = ?'
                    );
                    $stmt->execute([$trigger->getName()]);
                    $actualStatement = $stmt->fetchColumn();
                    if ($actualStatement === false) {
                        return [
                            'action' => 'requires_native',
                            'predicate' => $predicate,
                            'reason' => 'mview trigger is missing: ' . $trigger->getName(),
                        ];
                    }

                    foreach (se_updater_trigger_statements($trigger->getStatements()) as $expectedStatement) {
                        if ($expectedStatement !== '' && !str_contains((string)$actualStatement, $expectedStatement)) {
                            return [
                                'action' => 'requires_native',
                                'predicate' => $predicate,
                                'reason' => 'mview trigger statement differs: ' . $trigger->getName(),
                            ];
                        }
                    }
                    $checkedTriggers++;
                }
            }
        }

        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => $checkedIndexers . ' indexer hashes and ' . $checkedTriggers . ' mview triggers already match native recurring setup',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'indexer predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_configurable_sample_data_predicate(?object $objectManager): array {
    $predicate = 'all_indexers_valid_and_mview_backlog_empty';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for indexer state lookup',
        ];
    }

    try {
        $indexerCollectionFactory = $objectManager->get(\Magento\Indexer\Model\Indexer\CollectionFactory::class);
        $checkedIndexers = 0;
        $checkedViews = 0;
        foreach ($indexerCollectionFactory->create()->getItems() as $indexer) {
            $checkedIndexers++;
            $status = (string)$indexer->getStatus();
            if ($status !== \Magento\Framework\Indexer\StateInterface::STATUS_VALID) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'indexer is not valid: ' . $indexer->getId() . ' status=' . $status,
                ];
            }

            if (!$indexer->isScheduled()) {
                continue;
            }
            $view = $indexer->getView();
            if (!$view->isIdle()) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'mview is not idle: ' . $view->getId(),
                ];
            }
            $currentVersionId = $view->getChangelog()->getVersion();
            $stateVersionId = (int)$view->getState()->getVersionId();
            if ($stateVersionId < $currentVersionId) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'mview backlog exists for ' . $view->getId() . ': state=' . $stateVersionId . ' current=' . $currentVersionId,
                ];
            }
            $checkedViews++;
        }

        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => $checkedIndexers . ' indexers are valid and ' . $checkedViews . ' scheduled mview views have no backlog',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'configurable sample data predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_sales_sequence_predicate(PDO $pdo, string $prefix, ?object $objectManager): array {
    $predicate = 'sales_sequence_default_metadata_exists';
    if ($objectManager === null) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'Magento object manager unavailable for sales sequence entity lookup',
        ];
    }
    if (!se_updater_table_exists($pdo, $prefix, 'sales_sequence_meta')) {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'sales_sequence_meta table is missing',
        ];
    }

    try {
        $entityPool = $objectManager->get(\Magento\SalesSequence\Model\EntityPool::class);
        $entities = $entityPool->getEntities();
        $checked = 0;
        foreach ([0, 1] as $storeId) {
            foreach ($entities as $entityType) {
                $entityType = (string)$entityType;
                if (!preg_match('/^[A-Za-z0-9_]+$/', $entityType)) {
                    return [
                        'action' => 'unknown',
                        'predicate' => $predicate,
                        'reason' => 'unsafe sales sequence entity type: ' . $entityType,
                    ];
                }
                $expected = $prefix . 'sequence_' . $entityType . '_' . $storeId;
                $stmt = $pdo->prepare(
                    'SELECT sequence_table FROM ' . se_updater_table($prefix, 'sales_sequence_meta')
                    . ' WHERE entity_type = ? AND store_id = ?'
                );
                $stmt->execute([$entityType, $storeId]);
                $sequenceTable = $stmt->fetchColumn();
                if ($sequenceTable === false) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'missing sales sequence metadata for ' . $entityType . ' store ' . $storeId,
                    ];
                }
                if ((string)$sequenceTable !== $expected) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'sales sequence metadata for ' . $entityType . ' store ' . $storeId . ' points to ' . $sequenceTable . ', expected ' . $expected,
                    ];
                }
                $checked++;
            }
        }
        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => $checked . ' default sales sequence metadata rows already match native defaults',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'sales sequence predicate failed: ' . $e->getMessage(),
        ];
    }
}

function se_updater_handler(string $module, string $kind, string $className, string $path, array $classification): array {
    return [
        'module' => $module,
        'kind' => $kind,
        'class_name' => $className,
        'path' => $path,
        'action' => $classification['action'],
        'predicate' => $classification['predicate'] ?? null,
        'reason' => $classification['reason'],
    ];
}

function se_updater_classify(string $module, string $kind, PDO $pdo, string $prefix, ?object $objectManager): array {
    $externalFkPredicates = [
        'Magento_Catalog' => [[
            'entity' => \Magento\Catalog\Api\Data\CategoryInterface::class,
            'relations' => [['catalog_category_product', 'category_id']],
        ]],
        'Magento_CatalogInventory' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [['cataloginventory_stock_item', 'product_id']],
        ]],
        'Magento_Bundle' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [
                ['catalog_product_bundle_price_index', 'entity_id'],
                ['catalog_product_bundle_selection', 'product_id'],
            ],
        ]],
        'Magento_CatalogUrlRewrite' => [
            [
                'entity' => \Magento\Catalog\Api\Data\CategoryInterface::class,
                'relations' => [['catalog_url_rewrite_product_category', 'category_id']],
            ],
            [
                'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
                'relations' => [['catalog_url_rewrite_product_category', 'product_id']],
            ],
        ],
        'Magento_ConfigurableProduct' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [['catalog_product_super_link', 'product_id']],
        ]],
        'Magento_Weee' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [['weee_tax', 'entity_id']],
        ]],
        'Magento_Reports' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [
                ['report_viewed_product_aggregated_daily', 'product_id'],
                ['report_viewed_product_aggregated_monthly', 'product_id'],
                ['report_viewed_product_aggregated_yearly', 'product_id'],
                ['report_compared_product_index', 'product_id'],
                ['report_viewed_product_index', 'product_id'],
            ],
        ]],
        'Magento_ProductAlert' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [
                ['product_alert_price', 'product_id'],
                ['product_alert_stock', 'product_id'],
            ],
        ]],
        'Magento_Wishlist' => [[
            'entity' => \Magento\Catalog\Api\Data\ProductInterface::class,
            'relations' => [['wishlist_item', 'product_id']],
        ]],
    ];

    if ($kind === 'schema' && isset($externalFkPredicates[$module])) {
        return se_updater_external_fk_predicate($pdo, $prefix, $objectManager, $externalFkPredicates[$module]);
    }

    if ($module === 'Magento_Amqp' && $kind === 'schema') {
        return se_updater_amqp_topology_predicate($objectManager);
    }

    if ($module === 'Magento_Theme' && $kind === 'data') {
        return [
            'action' => 'requires_native',
            'predicate' => 'theme_registration_and_design_config_reindex_run_each_time',
            'reason' => 'native handler reindexes design_config_grid and registers filesystem themes',
        ];
    }

    if ($module === 'Magento_Indexer' && $kind === 'schema') {
        return se_updater_indexer_predicate($pdo, $prefix, $objectManager);
    }

    if ($module === 'Magento_Integration' && $kind === 'schema') {
        return se_updater_integration_predicate($objectManager);
    }

    if ($module === 'Magento_SalesSequence' && ($kind === 'schema' || $kind === 'data')) {
        return se_updater_sales_sequence_predicate($pdo, $prefix, $objectManager);
    }

    if ($module === 'Magento_DataExporter' && $kind === 'schema') {
        return se_updater_data_exporter_predicate($objectManager);
    }

    if ($module === 'Magento_MessageQueue' && $kind === 'schema') {
        return [
            'action' => 'requires_native',
            'predicate' => 'message_queue_poison_pill_written_each_run',
            'reason' => 'native handler writes a new queue poison pill version after each setup:upgrade',
        ];
    }

    if ($module === 'Magento_ConfigurableSampleData' && $kind === 'data') {
        return se_updater_configurable_sample_data_predicate($objectManager);
    }

    if ($module === 'Adyen_Payment' && $kind === 'data') {
        return [
            'action' => 'requires_native',
            'predicate' => 'adyen_payment_method_activation_writes_config_each_time',
            'reason' => 'native handler saves Adyen payment method active flags through config writer',
        ];
    }

    if ($module === 'Magento_Customer' && $kind === 'data') {
        if (!se_updater_table_exists($pdo, $prefix, 'customer_grid_flat')) {
            return [
                'action' => 'requires_native',
                'predicate' => 'customer_grid_flat_exists_and_customer_grid_not_invalid',
                'reason' => 'customer_grid_flat table is missing',
            ];
        }
        if (!se_updater_table_exists($pdo, $prefix, 'indexer_state')) {
            return [
                'action' => 'requires_native',
                'predicate' => 'customer_grid_flat_exists_and_customer_grid_not_invalid',
                'reason' => 'indexer_state table is missing',
            ];
        }
        $stmt = $pdo->prepare('SELECT status FROM ' . se_updater_table($prefix, 'indexer_state') . ' WHERE indexer_id = ?');
        $stmt->execute(['customer_grid']);
        $status = $stmt->fetchColumn();
        if ($status === false) {
            return [
                'action' => 'requires_native',
                'predicate' => 'customer_grid_flat_exists_and_customer_grid_not_invalid',
                'reason' => 'customer_grid indexer state is missing',
            ];
        }
        if ((string)$status === 'invalid') {
            return [
                'action' => 'requires_native',
                'predicate' => 'customer_grid_flat_exists_and_customer_grid_not_invalid',
                'reason' => 'customer_grid indexer is invalid',
            ];
        }
        return [
            'action' => 'predicate_skip',
            'predicate' => 'customer_grid_flat_exists_and_customer_grid_not_invalid',
            'reason' => 'customer_grid_flat exists and customer_grid indexer is not invalid',
        ];
    }

    if ($module === 'Magento_Cron' && $kind === 'schema') {
        if (!se_updater_table_exists($pdo, $prefix, 'cron_schedule')) {
            return [
                'action' => 'requires_native',
                'predicate' => 'no_running_cron_rows',
                'reason' => 'cron_schedule table is missing',
            ];
        }
        $stmt = $pdo->prepare('SELECT COUNT(*) FROM ' . se_updater_table($prefix, 'cron_schedule') . ' WHERE status = ?');
        $stmt->execute(['running']);
        $running = (int)$stmt->fetchColumn();
        if ($running > 0) {
            return [
                'action' => 'requires_native',
                'predicate' => 'no_running_cron_rows',
                'reason' => $running . ' running cron rows would be marked error by native recurring setup',
            ];
        }
        return [
            'action' => 'predicate_skip',
            'predicate' => 'no_running_cron_rows',
            'reason' => 'no running cron rows require upgrade termination cleanup',
        ];
    }

    if ($module === 'Magento_MysqlMq' && $kind === 'schema') {
        if (!se_updater_table_exists($pdo, $prefix, 'queue')) {
            return [
                'action' => 'requires_native',
                'predicate' => 'configured_queues_exist',
                'reason' => 'queue table is missing',
            ];
        }
        if ($objectManager === null) {
            return [
                'action' => 'unknown',
                'predicate' => 'configured_queues_exist',
                'reason' => 'Magento object manager unavailable for queue config lookup',
            ];
        }
        try {
            $queueConfig = $objectManager->get(\Magento\Framework\MessageQueue\Topology\ConfigInterface::class);
            $configured = [];
            foreach ($queueConfig->getQueues() as $queue) {
                $configured[] = $queue->getName();
            }
            $configured = array_values(array_unique($configured));
            $existing = $pdo->query('SELECT name FROM ' . se_updater_table($prefix, 'queue'))->fetchAll(PDO::FETCH_COLUMN);
            $missing = array_values(array_diff($configured, $existing));
            if (!empty($missing)) {
                return [
                    'action' => 'requires_native',
                    'predicate' => 'configured_queues_exist',
                    'reason' => 'missing queue rows: ' . implode(', ', array_slice($missing, 0, 10)),
                ];
            }
            return [
                'action' => 'predicate_skip',
                'predicate' => 'configured_queues_exist',
                'reason' => count($configured) . ' configured queues already exist',
            ];
        } catch (Throwable $e) {
            return [
                'action' => 'unknown',
                'predicate' => 'configured_queues_exist',
                'reason' => 'queue config predicate failed: ' . $e->getMessage(),
            ];
        }
    }

    if ($module === 'Magento_ServicesId' && $kind === 'data') {
        if ($objectManager === null) {
            return [
                'action' => 'unknown',
                'predicate' => 'services_id_cloud_config_empty',
                'reason' => 'Magento object manager unavailable for services config lookup',
            ];
        }
        try {
            $servicesConfig = $objectManager->get(\Magento\ServicesId\Model\ServicesConfigInterface::class);
            $environmentId = (string)$servicesConfig->getEnvironmentId();
            $cloudId = (string)$servicesConfig->getCloudId();
            if ($environmentId === '' || $cloudId === '') {
                return [
                    'action' => 'predicate_skip',
                    'predicate' => 'services_id_cloud_config_empty',
                    'reason' => 'environment id or cloud id is empty, so native handler would not call registry',
                ];
            }
            return [
                'action' => 'requires_native',
                'predicate' => 'services_id_cloud_config_empty',
                'reason' => 'environment id and cloud id are configured, registry update may be required',
            ];
        } catch (Throwable $e) {
            return [
                'action' => 'unknown',
                'predicate' => 'services_id_cloud_config_empty',
                'reason' => 'services config predicate failed: ' . $e->getMessage(),
            ];
        }
    }

    return [
        'action' => 'unknown',
        'predicate' => null,
        'reason' => 'no certified recurring predicate for ' . $module . ' ' . $kind,
    ];
}

$root = getenv('SE_UPDATER_ROOT') ?: getcwd();
$root = rtrim($root, DIRECTORY_SEPARATOR);
$envPath = $root . DIRECTORY_SEPARATOR . 'app/etc/env.php';
$configPath = $root . DIRECTORY_SEPARATOR . 'app/etc/config.php';
$bootstrapPath = $root . DIRECTORY_SEPARATOR . 'app/bootstrap.php';
if (!is_file($envPath)) {
    se_updater_fail('missing env.php: ' . $envPath, 10);
}
if (!is_file($configPath)) {
    se_updater_fail('missing config.php: ' . $configPath, 11);
}
if (!is_file($bootstrapPath)) {
    se_updater_fail('missing bootstrap.php: ' . $bootstrapPath, 12);
}

$env = require $envPath;
$config = require $configPath;
if (!is_array($env) || !is_array($config)) {
    se_updater_fail('env.php/config.php did not return arrays', 13);
}

$db = $env['db'] ?? [];
$connections = $db['connection'] ?? [];
$connectionName = $env['resource']['default_setup']['connection'] ?? 'default';
$connection = $connections[$connectionName] ?? $connections['default'] ?? null;
if (!is_array($connection)) {
    se_updater_fail('missing default DB connection in env.php', 14);
}
$prefix = (string)($db['table_prefix'] ?? '');
if ($prefix !== '' && !preg_match('/^[A-Za-z0-9_]+$/', $prefix)) {
    se_updater_fail('unsafe table prefix: ' . $prefix, 15);
}

$host = (string)($connection['host'] ?? 'localhost');
$dbname = (string)($connection['dbname'] ?? '');
$username = (string)($connection['username'] ?? '');
$password = (string)($connection['password'] ?? '');
$port = isset($connection['port']) ? (string)$connection['port'] : '';
if ($dbname === '') {
    se_updater_fail('missing DB name in env.php', 16);
}
if ($port === '' && preg_match('/^([^:]+):(\d+)$/', $host, $matches)) {
    $host = $matches[1];
    $port = $matches[2];
}
if ($host !== '' && $host[0] === '/') {
    $dsn = 'mysql:unix_socket=' . $host . ';dbname=' . $dbname . ';charset=utf8mb4';
} else {
    $dsn = 'mysql:host=' . $host . ';dbname=' . $dbname . ';charset=utf8mb4';
    if ($port !== '') {
        $dsn .= ';port=' . $port;
    }
}
$pdo = new PDO($dsn, $username, $password, [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
    PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
]);
$init = (string)($connection['initStatements'] ?? '');
if ($init !== '') {
    $pdo->exec($init);
}

require $bootstrapPath;
$objectManager = null;
try {
    $bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
    $objectManager = $bootstrap->getObjectManager();
} catch (Throwable $e) {
    $objectManager = null;
}

$registrar = new \Magento\Framework\Component\ComponentRegistrar();
$paths = $registrar->getPaths(\Magento\Framework\Component\ComponentRegistrar::MODULE);
$enabledModules = [];
foreach (($config['modules'] ?? []) as $module => $enabled) {
    if ($enabled) {
        $enabledModules[] = (string)$module;
    }
}

$handlers = [];
foreach ($enabledModules as $module) {
    $path = $paths[$module] ?? null;
    if ($path === null) {
        continue;
    }
    $baseClass = str_replace('_', '\\', $module) . '\\Setup';
    $schemaPath = $path . DIRECTORY_SEPARATOR . 'Setup' . DIRECTORY_SEPARATOR . 'Recurring.php';
    if (is_file($schemaPath)) {
        $handlers[] = se_updater_handler(
            $module,
            'schema',
            $baseClass . '\\Recurring',
            $schemaPath,
            se_updater_classify($module, 'schema', $pdo, $prefix, $objectManager)
        );
    }
    $dataPath = $path . DIRECTORY_SEPARATOR . 'Setup' . DIRECTORY_SEPARATOR . 'RecurringData.php';
    if (is_file($dataPath)) {
        $handlers[] = se_updater_handler(
            $module,
            'data',
            $baseClass . '\\RecurringData',
            $dataPath,
            se_updater_classify($module, 'data', $pdo, $prefix, $objectManager)
        );
    }
}

$data = [
    'schema_version' => 1,
    'enabled_modules' => count($enabledModules),
    'handlers' => $handlers,
];

echo json_encode($data, JSON_THROW_ON_ERROR);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringPlan {
    pub schema_version: u32,
    pub captured_at_unix: u64,
    pub enabled_modules: usize,
    pub handlers: Vec<RecurringHandler>,
    pub summary: RecurringSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringHandler {
    pub module: String,
    pub kind: RecurringKind,
    pub class_name: String,
    pub path: String,
    pub action: RecurringAction,
    pub predicate: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringKind {
    Schema,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringAction {
    PredicateSkip,
    RequiresNative,
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecurringSummary {
    pub handlers: usize,
    pub schema_handlers: usize,
    pub data_handlers: usize,
    pub predicate_skips: usize,
    pub requires_native: usize,
    pub unknown: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawRecurringPlan {
    schema_version: u32,
    enabled_modules: usize,
    handlers: Vec<RecurringHandler>,
}

impl RecurringPlan {
    pub fn has_blockers(&self) -> bool {
        self.handlers
            .iter()
            .any(|handler| handler.action != RecurringAction::PredicateSkip)
    }

    pub fn blockers(&self) -> impl Iterator<Item = &RecurringHandler> {
        self.handlers
            .iter()
            .filter(|handler| handler.action != RecurringAction::PredicateSkip)
    }
}

pub fn build_recurring_plan(root: &Path) -> Result<RecurringPlan> {
    let output = Command::new("php")
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(RECURRING_PLAN_PHP)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root)
        .output()
        .map_err(Error::RecurringProbeStart)?;

    if !output.status.success() {
        return Err(Error::RecurringProbeExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let raw = serde_json::from_slice::<RawRecurringPlan>(&output.stdout)?;
    Ok(build_plan(raw))
}

fn build_plan(raw: RawRecurringPlan) -> RecurringPlan {
    let mut summary = RecurringSummary {
        handlers: raw.handlers.len(),
        ..RecurringSummary::default()
    };

    for handler in &raw.handlers {
        match handler.kind {
            RecurringKind::Schema => summary.schema_handlers += 1,
            RecurringKind::Data => summary.data_handlers += 1,
        }
        match handler.action {
            RecurringAction::PredicateSkip => summary.predicate_skips += 1,
            RecurringAction::RequiresNative => summary.requires_native += 1,
            RecurringAction::Unknown => summary.unknown += 1,
        }
    }

    RecurringPlan {
        schema_version: RECURRING_PLAN_SCHEMA_VERSION.max(raw.schema_version),
        captured_at_unix: unix_now(),
        enabled_modules: raw.enabled_modules,
        handlers: raw.handlers,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_actions_and_kinds() {
        let plan = build_plan(RawRecurringPlan {
            schema_version: 1,
            enabled_modules: 2,
            handlers: vec![
                handler(
                    "Magento_Cron",
                    RecurringKind::Schema,
                    RecurringAction::PredicateSkip,
                ),
                handler(
                    "Magento_Theme",
                    RecurringKind::Data,
                    RecurringAction::Unknown,
                ),
                handler(
                    "Magento_Customer",
                    RecurringKind::Data,
                    RecurringAction::RequiresNative,
                ),
            ],
        });

        assert_eq!(plan.summary.handlers, 3);
        assert_eq!(plan.summary.schema_handlers, 1);
        assert_eq!(plan.summary.data_handlers, 2);
        assert_eq!(plan.summary.predicate_skips, 1);
        assert_eq!(plan.summary.unknown, 1);
        assert_eq!(plan.summary.requires_native, 1);
        assert!(plan.has_blockers());
    }

    fn handler(module: &str, kind: RecurringKind, action: RecurringAction) -> RecurringHandler {
        RecurringHandler {
            module: module.to_string(),
            kind,
            class_name: format!("{}\\Setup\\Recurring", module.replace('_', "\\")),
            path: format!("vendor/{module}/Setup/Recurring.php"),
            action,
            predicate: None,
            reason: "test".to_string(),
        }
    }
}
