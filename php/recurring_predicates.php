<?php
// Recurring planner predicates that need only PDO and the filesystem (plus static Magento /
// Composer registries, or an object manager passed in by the caller). Kept out of
// recurring_plan.php so they can be tested against a MySQL fixture; src/recurring.rs assembles
// this file in front of the planner.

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
 * Physical name of a logical table, as Magento's ResourceConnection::getTableName builds it:
 * the prefix is added unless the name already starts with it.
 */
function se_updater_physical_table(string $prefix, string $name): string {
    return ($prefix !== '' && strpos($name, $prefix) !== 0) ? $prefix . $name : $name;
}

/** Tables referenced by foreign keys on `$table`.`$column` (physical names). */
function se_updater_fk_referenced_tables(PDO $pdo, string $table, string $column): array {
    $stmt = $pdo->prepare(
        'SELECT DISTINCT referenced_table_name FROM information_schema.key_column_usage '
        . 'WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ? '
        . 'AND referenced_table_name IS NOT NULL ORDER BY 1'
    );
    $stmt->execute([$table, $column]);
    return array_map('strval', $stmt->fetchAll(PDO::FETCH_COLUMN));
}

function se_updater_physical_column_is_primary(PDO $pdo, string $table, string $column): ?bool {
    $stmt = $pdo->prepare('SELECT COLUMN_KEY FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?');
    $stmt->execute([$table, $column]);
    $key = $stmt->fetchColumn();
    return $key === false ? null : (string)$key === 'PRI';
}

/**
 * Proves Magento\Framework\Setup\ExternalFKSetup::install() would change nothing, for each
 * relation of each MetadataPool entity. Mirrors native matching: an FK matches on the
 * referencing column and the referenced table, never the referenced column.
 *
 * - Identifier in the primary key (Open Source): an FK external -> entity table must exist.
 * - Identifier not in the primary key (Commerce Content Staging, entity_id vs row_id): no FK
 *   external -> entity table may exist (native drops it), and for every FK on the entity
 *   identifier (entity_id -> sequence_*) the external column must reference the same table.
 */
function se_updater_external_fk_predicate(PDO $pdo, string $prefix, ?object $objectManager, array $groups): array {
    $predicate = 'external_fk_constraints_exist';
    $result = static fn(string $action, string $reason): array
        => ['action' => $action, 'predicate' => $predicate, 'reason' => $reason];
    if ($objectManager === null) {
        return $result('unknown', 'Magento object manager unavailable for metadata lookup');
    }

    try {
        $metadataPool = $objectManager->get(\Magento\Framework\EntityManager\MetadataPool::class);
        $checked = 0;
        foreach ($groups as $group) {
            $metadata = $metadataPool->getMetadata($group['entity']);
            // Already physical: EntityMetadata::getEntityTable() applies the prefix.
            $entityTable = (string)$metadata->getEntityTable();
            $entityColumn = (string)$metadata->getIdentifierField();
            if (!se_updater_physical_table_exists($pdo, $entityTable)) {
                return $result('requires_native', 'entity table is missing: ' . $entityTable);
            }
            $primary = se_updater_physical_column_is_primary($pdo, $entityTable, $entityColumn);
            if ($primary === null) {
                return $result('unknown', 'entity identifier column is missing: ' . $entityTable . '.' . $entityColumn);
            }
            $identifierTargets = $primary ? [] : se_updater_fk_referenced_tables($pdo, $entityTable, $entityColumn);
            if (!$primary && $identifierTargets === []) {
                return $result('unknown', 'non-primary entity identifier without foreign keys is not certified: ' . $entityTable . '.' . $entityColumn);
            }
            foreach ($group['relations'] as $relation) {
                [$externalName, $externalColumn] = $relation;
                $externalTable = se_updater_physical_table($prefix, $externalName);
                if (!se_updater_physical_table_exists($pdo, $externalTable)) {
                    return $result('requires_native', 'external table is missing: ' . $externalTable);
                }
                $references = se_updater_fk_referenced_tables($pdo, $externalTable, $externalColumn);
                $link = $externalTable . '.' . $externalColumn;
                if ($primary) {
                    if (!in_array($entityTable, $references, true)) {
                        return $result('requires_native', 'missing FK ' . $link . ' -> ' . $entityTable);
                    }
                    $checked++;
                    continue;
                }
                if (in_array($entityTable, $references, true)) {
                    return $result('requires_native', 'FK ' . $link . ' -> ' . $entityTable . ' is dropped by native setup for non-primary identifier ' . $entityColumn);
                }
                foreach ($identifierTargets as $target) {
                    if (!in_array($target, $references, true)) {
                        return $result('requires_native', 'missing FK ' . $link . ' -> ' . $target);
                    }
                    $checked++;
                }
            }
        }

        return $result('predicate_skip', $checked . ' external FK constraints already exist');
    } catch (Throwable $e) {
        return $result('unknown', 'external FK predicate failed: ' . $e->getMessage());
    }
}
