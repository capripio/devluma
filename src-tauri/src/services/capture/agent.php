<?php
/*
 * Devluma's capture script (ADR 0033). PHP loads it before each script only while "Dumps &
 * queries" is on. It watches dump()/dd() and, in Laravel, queries, log entries, views and
 * jobs, and sends them to Devluma on this computer. It never changes what the project does:
 * every step swallows its own errors, and without Devluma listening it does nothing.
 */
(static function () {
    $endpoint = @file_get_contents(__DIR__ . '/endpoint.json');
    $endpoint = $endpoint ? json_decode($endpoint, true) : null;
    if (!is_array($endpoint) || PHP_VERSION_ID < 80100 || !function_exists('OpenTelemetry\Instrumentation\hook')) {
        return;
    }

    $agent = new class ($endpoint) {
        private const MAX_TEXT = 20000;
        /** @var array<int, array<string, mixed>> */
        private array $queue = [];
        /** @var list<array<string, mixed>> Runs: the request or command, and jobs inside it. */
        private array $runs = [];
        /** @var resource|null */
        private $socket = null;
        private bool $gone = false;
        private bool $busy = false;
        private float $flushed;

        public function __construct(private array $endpoint)
        {
            $this->flushed = microtime(true);
            $cli = in_array(PHP_SAPI, ['cli', 'phpdbg'], true);
            $label = $cli
                ? trim('php ' . implode(' ', array_map('strval', $_SERVER['argv'] ?? [])))
                : ($_SERVER['REQUEST_METHOD'] ?? 'GET') . ' ' . ($_SERVER['HTTP_HOST'] ?? '')
                    . (strtok((string) ($_SERVER['REQUEST_URI'] ?? '/'), '?') ?: '/');
            $this->runs[] = $this->newRun($cli ? 'command' : 'request', $label);
        }

        private function newRun(string $kind, string $label): array
        {
            return ['id' => bin2hex(random_bytes(8)), 'kind' => $kind, 'label' => substr($label, 0, 300)];
        }

        public function start(): void
        {
            $hook = 'OpenTelemetry\Instrumentation\hook';
            $hook('Symfony\Component\VarDumper\VarDumper', 'dump', function ($class, array $params): void {
                $this->quietly(fn () => $this->dumped($params));
            });
            $hook('Illuminate\Foundation\Application', 'boot', function ($app): void {
                $this->quietly(fn () => $this->laravel($app));
            });
            register_shutdown_function(function (): void {
                // Again from inside: after the project's own shutdown functions.
                register_shutdown_function(function (): void {
                    $this->quietly(fn () => $this->finish());
                });
            });
        }

        private function quietly(callable $work): void
        {
            if ($this->busy || $this->gone) {
                return;
            }
            $this->busy = true;
            set_error_handler(static fn (): bool => true);
            try {
                $work();
            } catch (\Throwable) {
            } finally {
                restore_error_handler();
                $this->busy = false;
            }
        }

        private function dumped(array $params): void
        {
            $cloner = new \Symfony\Component\VarDumper\Cloner\VarCloner();
            $cloner->setMaxItems(1000);
            $cloner->setMaxString(5000);
            $dumper = new \Symfony\Component\VarDumper\Dumper\CliDumper();
            $dumper->setColors(false);
            $label = $params[1] ?? null;
            $this->add('dump', ['text' => rtrim((string) $dumper->dump($cloner->cloneVar($params[0] ?? null), true))]
                + ($label === null ? [] : ['title' => (string) $label]));
            // At once: the next line may be a breakpoint or a long wait.
            $this->flush();
        }

        private function laravel(object $app): void
        {
            if ($app->isBooted() || !$app->bound('events')) {
                return;
            }
            $on = function (string $event, callable $record) use ($app): void {
                $app['events']->listen($event, function (...$args) use ($record): void {
                    $this->quietly(static fn () => $record(...$args));
                });
            };
            $on('Illuminate\Database\Events\QueryExecuted', function ($e): void {
                $bindings = array_map([$this, 'binding'], array_slice($e->bindings, 0, 100));
                $this->add('query', [
                    'text' => (string) $e->sql,
                    'details' => implode("\n", $bindings),
                    'title' => (string) $e->connectionName,
                    'ms' => (float) $e->time,
                ]);
            });
            $on('Illuminate\Log\Events\MessageLogged', function ($e): void {
                $this->add('log', ['title' => (string) $e->level, 'text' => (string) $e->message]);
            });
            $on('composing: *', function (string $event): void {
                $this->add('view', ['text' => substr($event, strlen('composing: '))]);
            });
            $on('Illuminate\Queue\Events\JobProcessing', function ($e): void {
                $this->runs[] = $this->newRun('job', (string) $e->job->resolveName());
                $this->add('job', ['title' => 'started', 'text' => (string) $e->job->resolveName()]);
                $this->flush();
            });
            foreach (['Processed' => 'done', 'Failed' => 'failed'] as $name => $state) {
                $on('Illuminate\Queue\Events\Job' . $name, function ($e) use ($state): void {
                    $this->add('job', [
                        'title' => $state,
                        'text' => (string) $e->job->resolveName(),
                        'details' => isset($e->exception) ? $e->exception->getMessage() : '',
                    ]);
                    if (count($this->runs) > 1) {
                        array_pop($this->runs);
                    }
                    $this->flush();
                });
            }
        }

        private function binding(mixed $value): string
        {
            return match (true) {
                $value === null => 'null',
                is_bool($value) => $value ? 'true' : 'false',
                is_scalar($value) => substr((string) $value, 0, 500),
                $value instanceof \DateTimeInterface => $value->format('Y-m-d H:i:s'),
                $value instanceof \BackedEnum => (string) $value->value,
                $value instanceof \Stringable => substr((string) $value, 0, 500),
                default => get_debug_type($value),
            };
        }

        /** The project's own line: the first caller outside vendor and compiled views. */
        private function caller(): array
        {
            foreach (debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS, 80) as $frame) {
                $file = strtr($frame['file'] ?? '', '\\', '/');
                if ($file !== '' && $file !== strtr(__FILE__, '\\', '/') && !str_contains($file, '/vendor/')) {
                    return ['file' => $frame['file'], 'line' => $frame['line'] ?? 0];
                }
            }
            return [];
        }

        private function add(string $kind, array $data): void
        {
            foreach (['text', 'details', 'title'] as $key) {
                if (isset($data[$key]) && strlen($data[$key]) > self::MAX_TEXT) {
                    $data[$key] = substr($data[$key], 0, self::MAX_TEXT) . '…';
                }
            }
            $this->queue[] = ['run' => end($this->runs), 'kind' => $kind, 'at' => microtime(true)]
                + $data + ($kind === 'request' ? [] : $this->caller());
            if (count($this->queue) >= 100 || microtime(true) - $this->flushed > 0.5) {
                $this->flush();
            }
        }

        private function finish(): void
        {
            if ($this->runs[0]['kind'] === 'request' && class_exists('Illuminate\Foundation\Application', false)) {
                $this->runs = [$this->runs[0]];
                $this->add('request', [
                    'text' => $this->runs[0]['label'],
                    'title' => (string) (http_response_code() ?: 200),
                    'ms' => (microtime(true) - (float) ($_SERVER['REQUEST_TIME_FLOAT'] ?? microtime(true))) * 1000,
                ]);
            }
            $this->flush();
        }

        private function flush(): void
        {
            $this->flushed = microtime(true);
            if ($this->queue === []) {
                return;
            }
            $lines = '';
            if ($this->socket === null) {
                $socket = stream_socket_client('tcp://127.0.0.1:' . (int) $this->endpoint['port'], $code, $error, 0.2);
                if (!$socket) {
                    // Devluma isn't there: leave the project alone from here on.
                    $this->gone = true;
                    $this->queue = [];
                    return;
                }
                stream_set_blocking($socket, false);
                $this->socket = $socket;
                $lines = $this->endpoint['token'] . "\n";
            }
            foreach ($this->queue as $entry) {
                $lines .= json_encode($entry, JSON_INVALID_UTF8_SUBSTITUTE | JSON_PARTIAL_OUTPUT_ON_ERROR
                    | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE) . "\n";
            }
            $this->queue = [];
            $deadline = microtime(true) + 0.5;
            while ($lines !== '') {
                $sent = fwrite($this->socket, $lines);
                if ($sent === false || microtime(true) > $deadline) {
                    $this->gone = true;
                    return;
                }
                $lines = substr($lines, $sent);
                if ($sent === 0) {
                    usleep(2000);
                }
            }
        }
    };
    $agent->start();
})();
if (($devlumaPrepend = getenv('DEVLUMA_PREPEND')) !== false && $devlumaPrepend !== '') {
    // php.ini's own auto_prepend_file, which this script stands in for.
    require $devlumaPrepend;
}
unset($devlumaPrepend);
