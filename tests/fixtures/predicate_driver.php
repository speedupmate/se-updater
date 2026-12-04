<?php
// Test-only driver: connects like the planner and prints one predicate's result as JSON.
// Payload: {"function": "...", "args": [...]}; "__root__" in args is replaced by the root.
$root = (string)getenv('SE_UPDATER_ROOT');
$env = require $root . '/app/etc/env.php';
[$pdo, $prefix] = se_updater_connect($env);
$call = json_decode((string)file_get_contents((string)getenv('SE_UPDATER_TEST_CALL_FILE')), true);
$args = array_map(static fn($arg) => $arg === '__root__' ? $root : $arg, $call['args'] ?? []);
echo json_encode(call_user_func($call['function'], $pdo, $prefix, ...$args), JSON_THROW_ON_ERROR);
