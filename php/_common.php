<?php
// Shared prelude for every embedded script; src/php.rs prepends it.

function se_updater_fail(string $message, int $code): void {
    fwrite(STDERR, $message . PHP_EOL);
    exit($code);
}

/**
 * Class, message and location of an error. The trace only with SE_UPDATER_DEBUG=1, after a
 * marker that se-updater splits off and prints to its stderr without storing it.
 */
function se_updater_exception_message(Throwable $e): string {
    $message = get_class($e) . ': ' . $e->getMessage() . ' (' . $e->getFile() . ':' . $e->getLine() . ')';
    if (getenv('SE_UPDATER_DEBUG') === '1') {
        $message .= "\n--- se-updater trace ---\n" . $e->getTraceAsString();
    }
    return $message;
}
