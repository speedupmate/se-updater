<?php
// Shared prelude for scripts that read Magento's database without a bootstrap (DB probe,
// recurring runtime probe, recurring planner, message-queue executor). src/php.rs prepends it.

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

/**
 * Opens the connection Magento's setup uses (resource default_setup, else default) from
 * env.php, the way Magento does: host or unix socket, port, initStatements and
 * driver_options (for example PDO::MYSQL_ATTR_SSL_CA on databases that require TLS).
 *
 * @return array{0: PDO, 1: string, 2: string, 3: string} [pdo, table prefix, connection name, database name]
 */
function se_updater_connect(array $env): array {
    $db = $env['db'] ?? [];
    $connections = $db['connection'] ?? [];
    $connectionName = $env['resource']['default_setup']['connection'] ?? 'default';
    $connection = $connections[$connectionName] ?? $connections['default'] ?? null;
    if (!is_array($connection)) {
        se_updater_fail('missing default DB connection in env.php', 12);
    }

    $prefix = (string)($db['table_prefix'] ?? '');
    if ($prefix !== '' && !preg_match('/^[A-Za-z0-9_]+$/', $prefix)) {
        se_updater_fail('unsafe table prefix: ' . $prefix, 13);
    }

    $host = (string)($connection['host'] ?? 'localhost');
    $dbname = (string)($connection['dbname'] ?? '');
    $username = (string)($connection['username'] ?? '');
    $password = (string)($connection['password'] ?? '');
    $port = isset($connection['port']) ? (string)$connection['port'] : '';
    if ($dbname === '') {
        se_updater_fail('missing DB name in env.php', 14);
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

    $options = [];
    foreach ((array)($connection['driver_options'] ?? []) as $option => $value) {
        $options[$option] = $value;
    }
    // se-updater relies on exceptions and associative rows; these two always win.
    $options[PDO::ATTR_ERRMODE] = PDO::ERRMODE_EXCEPTION;
    $options[PDO::ATTR_DEFAULT_FETCH_MODE] = PDO::FETCH_ASSOC;
    $pdo = new PDO($dsn, $username, $password, $options);

    $init = (string)($connection['initStatements'] ?? '');
    if ($init !== '') {
        $pdo->exec($init);
    }

    return [$pdo, $prefix, (string)$connectionName, $dbname];
}
