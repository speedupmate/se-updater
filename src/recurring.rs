use crate::error::{Error, Result};
use crate::util::unix_now;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

pub const RECURRING_PLAN_SCHEMA_VERSION: u32 = 1;

pub(crate) const RECURRING_PLAN_PHP: &str = r#"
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


function se_updater_theme_registrations(string $root): array {
    $autoloadPath = $root . DIRECTORY_SEPARATOR . 'app' . DIRECTORY_SEPARATOR . 'autoload.php';
    if (!is_file($autoloadPath)) {
        return [];
    }
    require_once $autoloadPath;
    $nonComposerPath = $root . DIRECTORY_SEPARATOR . 'app' . DIRECTORY_SEPARATOR . 'etc' . DIRECTORY_SEPARATOR . 'NonComposerComponentRegistration.php';
    if (is_file($nonComposerPath)) {
        require_once $nonComposerPath;
    }
    if (!class_exists(\Magento\Framework\Component\ComponentRegistrar::class)) {
        return [];
    }

    $registrar = new \Magento\Framework\Component\ComponentRegistrar();
    $paths = $registrar->getPaths(\Magento\Framework\Component\ComponentRegistrar::THEME);
    $themes = [];
    foreach ($paths as $code => $path) {
        $parts = explode('/', (string)$code, 3);
        if (count($parts) !== 3) {
            return ['__error' => 'invalid registered theme code: ' . (string)$code];
        }
        $themeXmlPath = rtrim((string)$path, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR . 'theme.xml';
        if (!is_file($themeXmlPath)) {
            return ['__error' => 'registered theme is missing theme.xml: ' . (string)$code];
        }
        $previous = libxml_use_internal_errors(true);
        $xml = simplexml_load_file($themeXmlPath);
        libxml_clear_errors();
        libxml_use_internal_errors($previous);
        if (!$xml) {
            return ['__error' => 'registered theme has unreadable theme.xml: ' . (string)$code];
        }
        $area = $parts[0];
        $themePath = $parts[1] . '/' . $parts[2];
        $parent = trim((string)($xml->parent ?? ''));
        $themes[(string)$code] = [
            'code' => (string)$code,
            'area' => $area,
            'theme_path' => $themePath,
            'title' => trim((string)($xml->title ?? '')),
            'parent_code' => $parent === '' ? '' : $area . '/' . $parent,
        ];
    }
    ksort($themes);
    return $themes;
}

function se_updater_theme_predicate(PDO $pdo, string $prefix, string $root): array {
    $predicate = 'themes_registered_and_design_grid_current';
    foreach (['theme', 'design_config_grid_flat', 'indexer_state'] as $table) {
        if (!se_updater_table_exists($pdo, $prefix, $table)) {
            return [
                'action' => 'requires_native',
                'predicate' => $predicate,
                'reason' => $table . ' table is missing',
            ];
        }
    }

    $statusStmt = $pdo->prepare('SELECT status FROM ' . se_updater_table($prefix, 'indexer_state') . ' WHERE indexer_id = ?');
    $statusStmt->execute(['design_config_grid']);
    $status = $statusStmt->fetchColumn();
    if ($status === false) {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'design_config_grid indexer state is missing',
        ];
    }
    if ((string)$status === 'invalid') {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'design_config_grid indexer is invalid',
        ];
    }

    try {
        $registered = se_updater_theme_registrations($root);
        if (isset($registered['__error'])) {
            return [
                'action' => 'unknown',
                'predicate' => $predicate,
                'reason' => $registered['__error'],
            ];
        }
        if (empty($registered)) {
            return [
                'action' => 'unknown',
                'predicate' => $predicate,
                'reason' => 'no filesystem themes discovered for comparison',
            ];
        }

        $rows = $pdo->query(
            'SELECT theme_id, parent_id, theme_path, theme_title, area, type, code FROM '
            . se_updater_table($prefix, 'theme')
            . ' WHERE type = 0 ORDER BY area, theme_path'
        )->fetchAll(PDO::FETCH_ASSOC);
        $dbByCode = [];
        foreach ($rows as $row) {
            $key = (string)$row['area'] . '/' . (string)$row['theme_path'];
            $dbByCode[$key] = $row;
        }

        foreach ($registered as $code => $theme) {
            if (!isset($dbByCode[$code])) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'registered filesystem theme is missing from DB: ' . $code,
                ];
            }
            $dbTheme = $dbByCode[$code];
            if ((string)$dbTheme['code'] !== (string)$theme['theme_path']) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'theme DB code differs for ' . $code,
                ];
            }
            if ((string)$dbTheme['theme_title'] !== (string)$theme['title']) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'theme DB title differs for ' . $code,
                ];
            }
            if ($theme['parent_code'] !== '') {
                if (!isset($dbByCode[$theme['parent_code']])) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'theme parent is missing from DB: ' . $theme['parent_code'],
                    ];
                }
                if ((int)$dbTheme['parent_id'] !== (int)$dbByCode[$theme['parent_code']]['theme_id']) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'theme parent_id differs for ' . $code,
                    ];
                }
            }
        }

        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => count($registered) . ' filesystem themes already match DB and design_config_grid is not invalid',
        ];
    } catch (Throwable $e) {
        return [
            'action' => 'unknown',
            'predicate' => $predicate,
            'reason' => 'theme predicate failed: ' . $e->getMessage(),
        ];
    }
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
        $deploymentConfig = $objectManager->get(\Magento\Framework\App\DeploymentConfig::class);
        $queueConfig = $deploymentConfig->getConfigData(\Magento\Framework\Amqp\Config::QUEUE_CONFIG) ?: [];
        $hasNamedAmqpConnections = isset($queueConfig['connections'])
            && is_array($queueConfig['connections'])
            && !empty($queueConfig['connections']);
        if (!$hasNamedAmqpConnections && !isset($queueConfig[\Magento\Framework\Amqp\Config::AMQP_CONFIG])) {
            return [
                'action' => 'predicate_skip',
                'predicate' => $predicate,
                'reason' => 'no AMQP deployment connections are configured',
            ];
        }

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
        $objectManagerConfig = $objectManager->get(\Magento\Framework\ObjectManager\ConfigInterface::class);
        $feedIndexers = 0;
        $notScheduled = [];
        foreach ($indexerCollection->getItems() as $indexer) {
            try {
                $actionClass = $objectManagerConfig->getInstanceType($indexer->getActionClass());
            } catch (Throwable $e) {
                continue;
            }
            if (is_a($actionClass, \Magento\DataExporter\Model\Indexer\FeedIndexer::class, true)) {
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
        $stateRows = $pdo->query(
            'SELECT indexer_id, hash_config FROM ' . se_updater_table($prefix, 'indexer_state')
        )->fetchAll(PDO::FETCH_KEY_PAIR);
        $triggerStatements = $pdo->query(
            'SELECT TRIGGER_NAME, ACTION_STATEMENT FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()'
        )->fetchAll(PDO::FETCH_KEY_PAIR);
        $checkedIndexers = 0;
        $checkedTriggers = 0;
        foreach ($indexers as $indexerId => $config) {
            if (!array_key_exists($indexerId, $stateRows)) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'indexer state is missing for ' . $indexerId,
                ];
            }
            $hashConfig = $stateRows[$indexerId];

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
                    $triggerName = $trigger->getName();
                    if (!array_key_exists($triggerName, $triggerStatements)) {
                        return [
                            'action' => 'requires_native',
                            'predicate' => $predicate,
                            'reason' => 'mview trigger is missing: ' . $triggerName,
                        ];
                    }
                    $actualStatement = $triggerStatements[$triggerName];

                    foreach (se_updater_trigger_statements($trigger->getStatements()) as $expectedStatement) {
                        if ($expectedStatement !== '' && !str_contains((string)$actualStatement, $expectedStatement)) {
                            return [
                                'action' => 'requires_native',
                                'predicate' => $predicate,
                                'reason' => 'mview trigger statement differs: ' . $triggerName,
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
    $predicate = 'indexers_clean_or_stale_working_and_mview_backlog_empty';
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
        $staleWorkingIndexers = [];
        $now = time();
        foreach ($indexerCollectionFactory->create()->getItems() as $indexer) {
            $checkedIndexers++;
            $status = (string)$indexer->getStatus();
            $indexerId = (string)$indexer->getId();
            $isScheduled = (bool)$indexer->isScheduled();

            if ($status !== \Magento\Framework\Indexer\StateInterface::STATUS_VALID
                && $status !== \Magento\Framework\Indexer\StateInterface::STATUS_WORKING
            ) {
                return [
                    'action' => 'requires_native',
                    'predicate' => $predicate,
                    'reason' => 'indexer is not clean: ' . $indexerId . ' status=' . $status,
                ];
            }

            if (!$isScheduled) {
                if ($status === \Magento\Framework\Indexer\StateInterface::STATUS_WORKING) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'non-scheduled indexer is working: ' . $indexerId,
                    ];
                }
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

            if ($status === \Magento\Framework\Indexer\StateInterface::STATUS_WORKING) {
                $updated = strtotime((string)$indexer->getState()->getUpdated());
                if ($updated === false) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'working indexer has unreadable updated timestamp: ' . $indexerId,
                    ];
                }
                $ageSeconds = $now - $updated;
                if ($ageSeconds < 300) {
                    return [
                        'action' => 'requires_native',
                        'predicate' => $predicate,
                        'reason' => 'working indexer is recent: ' . $indexerId . ' age_seconds=' . $ageSeconds,
                    ];
                }
                $staleWorkingIndexers[] = $indexerId;
            }
        }

        $reason = $checkedIndexers . ' indexers are valid';
        if (!empty($staleWorkingIndexers)) {
            $reason = $checkedIndexers . ' indexers are valid or stale-working (' . implode(', ', $staleWorkingIndexers) . ')';
        }
        $reason .= ' and ' . $checkedViews . ' scheduled mview views have no backlog';

        return [
            'action' => 'predicate_skip',
            'predicate' => $predicate,
            'reason' => $reason,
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

function se_updater_elapsed_ms(float $start): int {
    return (int)round((microtime(true) - $start) * 1000);
}

function se_updater_handler(string $module, string $kind, string $className, string $path, array $classification, int $classificationElapsedMs): array {
    $handler = [
        'module' => $module,
        'kind' => $kind,
        'class_name' => $className,
        'path' => $path,
        'action' => $classification['action'],
        'predicate' => $classification['predicate'] ?? null,
        'reason' => $classification['reason'],
        'classification_elapsed_ms' => $classificationElapsedMs,
    ];
    if (isset($classification['profile']) && is_array($classification['profile'])) {
        $handler['profile'] = $classification['profile'];
    }
    return $handler;
}

function se_updater_profile_key(string $module, string $kind, string $className): string {
    return $module . '|' . $kind . '|' . $className;
}

function se_updater_profile_handlers(): array {
    $payload = getenv('SE_UPDATER_RECURRING_PROFILE_HANDLERS') ?: '';
    if ($payload === '') {
        return [];
    }
    $decoded = json_decode($payload, true, 512, JSON_THROW_ON_ERROR);
    if (!is_array($decoded)) {
        se_updater_fail('recurring profile handler payload must decode to an array', 18);
    }

    $handlers = [];
    foreach ($decoded as $profileHandler) {
        if (!is_array($profileHandler)) {
            se_updater_fail('recurring profile handler entry must be an object', 19);
        }
        $module = (string)($profileHandler['module'] ?? '');
        $kind = (string)($profileHandler['kind'] ?? '');
        $className = (string)($profileHandler['class_name'] ?? '');
        if ($module === '' || ($kind !== 'schema' && $kind !== 'data') || $className === '') {
            se_updater_fail('invalid recurring profile handler match fields', 20);
        }
        $handlers[se_updater_profile_key($module, $kind, $className)] = $profileHandler;
    }
    return $handlers;
}

function se_updater_profile_metadata(array $profileHandler, string $mode): array {
    $profile = $profileHandler['profile'] ?? [];
    if (!is_array($profile)) {
        $profile = [];
    }
    $profile['mode'] = $mode;
    return $profile;
}

function se_updater_profile_bridge_classification(array $profileHandler): array {
    $profile = $profileHandler['profile'] ?? [];
    $profileName = is_array($profile) ? (string)($profile['name'] ?? 'unknown') : 'unknown';
    return [
        'action' => 'requires_native',
        'predicate' => 'third_party_profile_bridge_execute',
        'reason' => (string)($profileHandler['reason'] ?? ('third-party recurring profile ' . $profileName . ' permits Magento bridge execution')),
        'profile' => se_updater_profile_metadata($profileHandler, 'bridge_execute'),
    ];
}

function se_updater_profile_dirty_classification(array $profileHandler, string $predicate, string $reason): array {
    if (($profileHandler['fallback_mode'] ?? null) === 'bridge_execute') {
        return [
            'action' => 'requires_native',
            'predicate' => $predicate,
            'reason' => 'profile predicate did not prove clean: ' . $reason . '; bridge execution permitted',
            'profile' => se_updater_profile_metadata($profileHandler, 'bridge_execute'),
        ];
    }
    return [
        'action' => 'unknown',
        'predicate' => $predicate,
        'reason' => 'profile predicate did not prove clean: ' . $reason,
        'profile' => se_updater_profile_metadata($profileHandler, (string)($profileHandler['mode'] ?? 'unknown')),
    ];
}

function se_updater_profile_config_fanout_classification(?object $objectManager, array $profileHandler): array {
    $predicateName = 'third_party_profile_config_fanout_equals';
    $predicate = $profileHandler['config_fanout_equals'] ?? null;
    if (!is_array($predicate)) {
        return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'profile config fanout predicate is missing');
    }
    if ($objectManager === null) {
        return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'Magento object manager unavailable');
    }

    try {
        $sourcePath = (string)($predicate['source_path'] ?? '');
        $targetTemplate = (string)($predicate['target_template'] ?? '');
        $methodSource = (string)($predicate['method_source'] ?? '');
        $methodPrefix = (string)($predicate['method_prefix'] ?? '');
        $excludedMethods = $predicate['excluded_methods'] ?? [];
        $sourceScope = (string)($predicate['source_scope'] ?? 'store');
        $sourceScopeId = $predicate['source_scope_id'] ?? null;
        $targetScope = (string)($predicate['target_scope'] ?? 'default');
        $targetScopeId = (int)($predicate['target_scope_id'] ?? 0);

        if ($sourcePath === '' || $targetTemplate === '' || strpos($targetTemplate, '{method}') === false) {
            return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'invalid config fanout paths');
        }
        if ($methodSource !== 'magento_payment_methods') {
            return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'unsupported config fanout method source: ' . $methodSource);
        }
        if (!is_array($excludedMethods)) {
            return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'excluded_methods must be an array');
        }

        $scopeConfig = $objectManager->get(\Magento\Framework\App\Config\ScopeConfigInterface::class);
        $paymentHelper = $objectManager->get(\Magento\Payment\Helper\Data::class);
        $resource = $objectManager->get(\Magento\Framework\App\ResourceConnection::class);
        $connection = $resource->getConnection();
        $table = $resource->getTableName('core_config_data');

        $sourceValue = $scopeConfig->getValue($sourcePath, $sourceScope, $sourceScopeId);
        $expectedValue = ((string)$sourceValue === '1') ? '1' : '0';

        $rawMethods = $paymentHelper->getPaymentMethodList();
        if (!is_array($rawMethods)) {
            return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'payment method list did not return an array');
        }
        $methods = [];
        foreach ($rawMethods as $code => $_title) {
            $code = (string)$code;
            if ($methodPrefix !== '' && strpos($code, $methodPrefix) !== 0) {
                continue;
            }
            if (in_array($code, $excludedMethods, true)) {
                continue;
            }
            $methods[] = $code;
        }
        sort($methods);
        if (empty($methods)) {
            return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'no payment methods matched ' . $methodPrefix . '; cannot prove the handler is a no-op');
        }

        $missing = [];
        $different = [];
        foreach ($methods as $method) {
            $targetPath = str_replace('{method}', $method, $targetTemplate);
            $select = $connection->select()
                ->from($table, ['value'])
                ->where('scope = ?', $targetScope)
                ->where('scope_id = ?', $targetScopeId)
                ->where('path = ?', $targetPath)
                ->limit(1);
            $value = $connection->fetchOne($select);
            if ($value === false) {
                $missing[] = $targetPath;
                continue;
            }
            if ((string)$value !== $expectedValue) {
                $different[] = $targetPath . '=' . (string)$value;
            }
        }

        if (empty($missing) && empty($different)) {
            return [
                'action' => 'predicate_skip',
                'predicate' => $predicateName,
                'reason' => count($methods) . ' config fanout rows already equal ' . $expectedValue,
                'profile' => se_updater_profile_metadata($profileHandler, 'config_fanout_equals'),
            ];
        }

        $parts = [];
        if (!empty($missing)) {
            $parts[] = count($missing) . ' missing target config rows';
        }
        if (!empty($different)) {
            $parts[] = count($different) . ' target config rows differ from ' . $expectedValue;
        }
        return se_updater_profile_dirty_classification($profileHandler, $predicateName, implode('; ', $parts));
    } catch (Throwable $e) {
        return se_updater_profile_dirty_classification($profileHandler, $predicateName, 'config fanout predicate failed: ' . $e->getMessage());
    }
}


function se_updater_customer_grid_predicate(PDO $pdo, string $prefix): array {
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

function se_updater_no_running_cron_rows_predicate(PDO $pdo, string $prefix): array {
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

function se_updater_configured_queues_predicate(PDO $pdo, string $prefix, ?object $objectManager): array {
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

function se_updater_services_id_cloud_config_predicate(?object $objectManager): array {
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

/**
 * Mirrors Hyva\\Theme\\Setup\\RecurringData: for each Hyvä default theme package installed at
 * >= 1.3.21 the handler sets theme.parent_id to NULL. Clean when no such row has a parent.
 */
function se_updater_hyva_default_theme_parent_predicate(PDO $pdo, string $prefix): array {
    $predicate = 'hyva_default_theme_parent_null';
    if (!class_exists(\Composer\InstalledVersions::class)) {
        return ['action' => 'unknown', 'predicate' => $predicate, 'reason' => 'Composer InstalledVersions is unavailable'];
    }
    if (!se_updater_table_exists($pdo, $prefix, 'theme')) {
        return ['action' => 'unknown', 'predicate' => $predicate, 'reason' => 'theme table is missing'];
    }
    $themes = [
        'Hyva/default' => 'hyva-themes/magento2-default-theme',
        'Hyva/default-csp' => 'hyva-themes/magento2-default-theme-csp',
    ];
    $stmt = $pdo->prepare('SELECT parent_id FROM ' . se_updater_table($prefix, 'theme') . ' WHERE code = ?');
    $checked = 0;
    foreach ($themes as $themeCode => $packageName) {
        $version = \Composer\InstalledVersions::isInstalled($packageName)
            ? \Composer\InstalledVersions::getVersion($packageName)
            : null;
        if ($version === null || !version_compare('1.3.21', $version, '<=')) {
            continue;
        }
        $checked++;
        $stmt->execute([$themeCode]);
        $row = $stmt->fetch(PDO::FETCH_ASSOC);
        if ($row !== false && $row['parent_id'] !== null) {
            return [
                'action' => 'requires_native',
                'predicate' => $predicate,
                'reason' => $themeCode . ' parent_id is ' . $row['parent_id'] . ' and would be reset to NULL',
            ];
        }
    }
    return [
        'action' => 'predicate_skip',
        'predicate' => $predicate,
        'reason' => $checked . ' Hyvä default theme(s) at >= 1.3.21 already have no parent',
    ];
}

/**
 * Mirrors Hyva\\Theme\\Setup\\Recurring, which writes HyvaModulesConfig::getJson() to
 * app/etc/hyva-themes.json. getJson() is read-only, so the check computes the same content and
 * compares it with the file byte for byte.
 */
function se_updater_hyva_modules_config_predicate(?object $objectManager): array {
    $predicate = 'hyva_modules_config_file_current';
    if ($objectManager === null) {
        return ['action' => 'unknown', 'predicate' => $predicate, 'reason' => 'Magento object manager unavailable for Hyvä config generation'];
    }
    try {
        $configClass = \Hyva\Theme\Model\HyvaModulesConfig::class;
        $expected = $objectManager->get($configClass)->getJson();
        $path = BP . DIRECTORY_SEPARATOR
            . trim($configClass::PATH, DIRECTORY_SEPARATOR) . DIRECTORY_SEPARATOR
            . strtolower($configClass::FILE);
        if (!is_file($path)) {
            return ['action' => 'requires_native', 'predicate' => $predicate, 'reason' => 'app/etc/hyva-themes.json is missing'];
        }
        if (file_get_contents($path) !== $expected) {
            return ['action' => 'requires_native', 'predicate' => $predicate, 'reason' => 'app/etc/hyva-themes.json differs from generated content'];
        }
        return ['action' => 'predicate_skip', 'predicate' => $predicate, 'reason' => 'app/etc/hyva-themes.json already equals generated content'];
    } catch (Throwable $e) {
        return ['action' => 'unknown', 'predicate' => $predicate, 'reason' => 'Hyvä config generation failed: ' . $e->getMessage()];
    }
}

/**
 * The direct SQL poison-pill write mirrors Magento's own PoisonPill resource model. It is only
 * equivalent when that implementation is the active preference and nothing intercepts put().
 */
function se_updater_poison_pill_guard(?object $objectManager): ?string {
    if ($objectManager === null) {
        return 'Magento object manager unavailable for poison pill preference lookup';
    }
    try {
        $expected = 'Magento\\MessageQueue\\Model\\ResourceModel\\PoisonPill';
        $config = $objectManager->get(\Magento\Framework\ObjectManager\ConfigInterface::class);
        $preference = ltrim((string)$config->getPreference(\Magento\Framework\MessageQueue\PoisonPill\PoisonPillPutInterface::class), '\\');
        if ($preference !== $expected) {
            return 'PoisonPillPutInterface preference is ' . $preference . ', expected ' . $expected;
        }
        $pluginList = $objectManager->get(\Magento\Framework\Interception\PluginListInterface::class);
        if ($pluginList->getNext($expected, 'put') !== null) {
            return 'plugins intercept ' . $expected . '::put';
        }
        return null;
    } catch (Throwable $e) {
        return 'poison pill preference check failed: ' . $e->getMessage();
    }
}

function se_updater_apply_profile_classification(
    string $module,
    string $kind,
    string $className,
    string $handlerPath,
    array $classification,
    PDO $pdo,
    string $prefix,
    ?object $objectManager,
    array $profileHandlers,
    string $root
): array {
    if (($classification['action'] ?? '') !== 'unknown') {
        return $classification;
    }

    $key = se_updater_profile_key($module, $kind, $className);
    if (!isset($profileHandlers[$key])) {
        return $classification;
    }

    $profileHandler = $profileHandlers[$key];
    $mode = (string)($profileHandler['mode'] ?? '');
    $certifiedDigests = $profileHandler['source_sha256'] ?? [];
    if (!is_array($certifiedDigests)) {
        $certifiedDigests = [];
    }
    if (!empty($certifiedDigests)) {
        $currentDigest = is_file($handlerPath) ? hash_file('sha256', $handlerPath) : false;
        if ($currentDigest === false || !in_array($currentDigest, $certifiedDigests, true)) {
            return [
                'action' => 'unknown',
                'predicate' => null,
                'reason' => 'handler source not certified by profile (sha256 ' . ($currentDigest === false ? 'unreadable' : $currentDigest) . ')',
                'profile' => se_updater_profile_metadata($profileHandler, $mode),
            ];
        }
    }
    if ($mode === 'bridge_execute') {
        return se_updater_profile_bridge_classification($profileHandler);
    }
    if ($mode === 'config_fanout_equals') {
        return se_updater_profile_config_fanout_classification($objectManager, $profileHandler);
    }
    if ($mode === 'customer_grid_flat_current') {
        $classification = se_updater_customer_grid_predicate($pdo, $prefix);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'no_running_cron_rows') {
        $classification = se_updater_no_running_cron_rows_predicate($pdo, $prefix);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'services_id_cloud_config_empty') {
        $classification = se_updater_services_id_cloud_config_predicate($objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'external_fk_constraints_exist') {
        $groups = $profileHandler['external_fk_constraints_exist'] ?? null;
        if (!is_array($groups) || empty($groups)) {
            return [
                'action' => 'unknown',
                'predicate' => 'external_fk_constraints_exist',
                'reason' => 'external_fk_constraints_exist profile mode requires external_fk_constraints_exist groups',
                'profile' => se_updater_profile_metadata($profileHandler, $mode),
            ];
        }
        $classification = se_updater_external_fk_predicate($pdo, $prefix, $objectManager, $groups);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'indexer_state_hashes_and_mview_triggers_match') {
        $classification = se_updater_indexer_predicate($pdo, $prefix, $objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'no_amqp_topology_resources') {
        $classification = se_updater_amqp_topology_predicate($objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'no_config_based_integrations') {
        $classification = se_updater_integration_predicate($objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'sales_sequence_defaults_match') {
        $classification = se_updater_sales_sequence_predicate($pdo, $prefix, $objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'data_exporter_feed_indexers_scheduled') {
        $classification = se_updater_data_exporter_predicate($objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'configured_queues_exist') {
        $classification = se_updater_configured_queues_predicate($pdo, $prefix, $objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'configurable_sample_data_indexers_current') {
        $classification = se_updater_configurable_sample_data_predicate($objectManager);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'theme_registered_and_design_grid_current') {
        $classification = se_updater_theme_predicate($pdo, $prefix, $root);
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'hyva_default_theme_parent_null') {
        $classification = se_updater_hyva_default_theme_parent_predicate($pdo, $prefix);
        if ($classification['action'] !== 'predicate_skip') {
            return se_updater_profile_dirty_classification($profileHandler, $classification['predicate'], $classification['reason']);
        }
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'hyva_modules_config_file_current') {
        $classification = se_updater_hyva_modules_config_predicate($objectManager);
        if ($classification['action'] !== 'predicate_skip') {
            return se_updater_profile_dirty_classification($profileHandler, $classification['predicate'], $classification['reason']);
        }
        $classification['profile'] = se_updater_profile_metadata($profileHandler, $mode);
        return $classification;
    }
    if ($mode === 'message_queue_poison_pill_sql') {
        $guard = se_updater_poison_pill_guard($objectManager);
        if ($guard !== null) {
            return [
                'action' => 'unknown',
                'predicate' => 'message_queue_poison_pill_written_each_run',
                'reason' => $guard,
                'profile' => se_updater_profile_metadata($profileHandler, $mode),
            ];
        }
        return [
            'action' => 'requires_native',
            'predicate' => 'message_queue_poison_pill_written_each_run',
            'reason' => (string)($profileHandler['reason'] ?? 'native handler writes a new queue poison pill version after each setup:upgrade'),
            'profile' => se_updater_profile_metadata($profileHandler, $mode),
        ];
    }

    return [
        'action' => 'unknown',
        'predicate' => null,
        'reason' => 'unsupported recurring profile mode: ' . $mode,
        'profile' => se_updater_profile_metadata($profileHandler, $mode),
    ];
}

function se_updater_classify(string $module, string $kind): array {
    // Every certified handler is classified through a profile. Anything without one is unknown
    // and forces native setup:upgrade.
    return [
        'action' => 'unknown',
        'predicate' => null,
        'reason' => 'no certified recurring profile for ' . $module . ' ' . $kind,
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

$profileHandlers = se_updater_profile_handlers();
$handlers = [];
foreach ($enabledModules as $module) {
    $path = $paths[$module] ?? null;
    if ($path === null) {
        continue;
    }
    $baseClass = str_replace('_', '\\', $module) . '\\Setup';
    $schemaPath = $path . DIRECTORY_SEPARATOR . 'Setup' . DIRECTORY_SEPARATOR . 'Recurring.php';
    if (is_file($schemaPath)) {
        $className = $baseClass . '\\Recurring';
        $classificationStart = microtime(true);
        $classification = se_updater_classify($module, 'schema');
        $classification = se_updater_apply_profile_classification(
            $module,
            'schema',
            $className,
            $schemaPath,
            $classification,
            $pdo,
            $prefix,
            $objectManager,
            $profileHandlers,
            $root
        );
        $classificationElapsedMs = se_updater_elapsed_ms($classificationStart);
        $handlers[] = se_updater_handler(
            $module,
            'schema',
            $className,
            $schemaPath,
            $classification,
            $classificationElapsedMs
        );
    }
    $dataPath = $path . DIRECTORY_SEPARATOR . 'Setup' . DIRECTORY_SEPARATOR . 'RecurringData.php';
    if (is_file($dataPath)) {
        $className = $baseClass . '\\RecurringData';
        $classificationStart = microtime(true);
        $classification = se_updater_classify($module, 'data');
        $classification = se_updater_apply_profile_classification(
            $module,
            'data',
            $className,
            $dataPath,
            $classification,
            $pdo,
            $prefix,
            $objectManager,
            $profileHandlers,
            $root
        );
        $classificationElapsedMs = se_updater_elapsed_ms($classificationStart);
        $handlers[] = se_updater_handler(
            $module,
            'data',
            $className,
            $dataPath,
            $classification,
            $classificationElapsedMs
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<RecurringHandlerProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringHandlerProfile {
    pub name: String,
    pub path: String,
    pub mode: RecurringProfileMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<RecurringProfilePackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringProfilePackage {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringProfileMode {
    BridgeExecute,
    ConfigFanoutEquals,
    ConfigurableSampleDataIndexersCurrent,
    ConfiguredQueuesExist,
    CustomerGridFlatCurrent,
    DataExporterFeedIndexersScheduled,
    ExternalFkConstraintsExist,
    IndexerStateHashesAndMviewTriggersMatch,
    NoAmqpTopologyResources,
    NoConfigBasedIntegrations,
    NoRunningCronRows,
    SalesSequenceDefaultsMatch,
    ServicesIdCloudConfigEmpty,
    ThemeRegisteredAndDesignGridCurrent,
    MessageQueuePoisonPillSql,
    HyvaDefaultThemeParentNull,
    HyvaModulesConfigFileCurrent,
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

pub fn build_recurring_plan_with_profile_payload(
    root: &Path,
    profile_payload: Option<&str>,
) -> Result<RecurringPlan> {
    let mut command = Command::new("php");
    command
        .arg("-d")
        .arg("display_errors=stderr")
        .arg("-r")
        .arg(RECURRING_PLAN_PHP)
        .current_dir(root)
        .env("SE_UPDATER_ROOT", root);
    if let Some(profile_payload) = profile_payload {
        command.env("SE_UPDATER_RECURRING_PROFILE_HANDLERS", profile_payload);
    }

    let output = command.output().map_err(Error::RecurringProbeStart)?;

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
    let summary = summarize_handlers(&raw.handlers);

    RecurringPlan {
        schema_version: RECURRING_PLAN_SCHEMA_VERSION.max(raw.schema_version),
        captured_at_unix: unix_now(),
        enabled_modules: raw.enabled_modules,
        handlers: raw.handlers,
        summary,
    }
}

fn summarize_handlers(handlers: &[RecurringHandler]) -> RecurringSummary {
    let mut summary = RecurringSummary {
        handlers: handlers.len(),
        ..RecurringSummary::default()
    };

    for handler in handlers {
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

    summary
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
            classification_elapsed_ms: None,
            profile: None,
        }
    }
}
