import { Cause, Clock, Duration, Effect, Exit } from "effect";

export function attempt<Value>(evaluate: () => Value) {
  return Effect.try({ try: evaluate, catch: (error) => error });
}

export function fromPromise<Value>(
  evaluate: (signal: AbortSignal) => PromiseLike<Value>,
) {
  return Effect.tryPromise({ try: evaluate, catch: (error) => error });
}

/** Preserve the caller's abort reason and public error classes at the JS boundary. */
export async function runSdkEffect<Value>(
  operation: Effect.Effect<Value, unknown>,
  signal?: AbortSignal,
): Promise<Value> {
  signal?.throwIfAborted();
  try {
    return await Effect.runPromise(operation, { signal });
  } catch (error) {
    signal?.throwIfAborted();
    throw error;
  }
}

/** Background housekeeping timers should let a Node process exit. */
export function withUnrefTimers<Value, Failure, Requirements>(
  operation: Effect.Effect<Value, Failure, Requirements>,
) {
  return Effect.gen(function* () {
    const clock = yield* Clock.Clock;
    const backgroundClock: Clock.Clock = Object.assign(Object.create(clock), {
      sleep: (duration: Duration.Duration) =>
        Effect.callback<void>((resume) => {
          const timer = setTimeout(
            () => resume(Effect.void),
            Duration.toMillis(duration),
          );
          if (typeof timer === "object") timer.unref?.();
          return Effect.sync(() => clearTimeout(timer));
        }),
    });
    return yield* operation.pipe(
      Effect.provideService(Clock.Clock, backgroundClock),
    );
  });
}

export function startBackground<Value>(
  operation: Effect.Effect<Value, unknown>,
  message: string,
  signal?: AbortSignal,
) {
  const fiber = Effect.runFork(operation, { signal });
  fiber.addObserver((exit) => {
    if (Exit.isFailure(exit) && !Cause.hasInterruptsOnly(exit.cause))
      console.warn(message, Cause.squash(exit.cause));
  });
  return fiber;
}
