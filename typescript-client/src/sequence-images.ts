import { Effect, type Fiber } from "effect";
import type { ApiSchemas } from "./generated/api-schemas.js";
import type { SequenceImageHistory } from "./robot-tool-types.js";
import { withUnrefTimers } from "./sdk-effect.js";

export type SequenceImageSelection = { readonly executionId: string };

type LatestSequence =
  | { kind: "empty" }
  | { kind: "submitting"; submission: symbol; callId: string }
  | {
      kind: "selected";
      selection: SequenceImageSelection;
      callId: string;
      cached?: {
        history: SequenceImageHistory;
        expiresAt: number;
        expiry: Fiber.Fiber<void>;
      };
    };

export class SequenceImages {
  private latest: LatestSequence = { kind: "empty" };

  clear(): void {
    if (this.latest.kind === "selected")
      this.latest.cached?.expiry.interruptUnsafe();
    this.latest = { kind: "empty" };
  }

  beginSubmission(callId: string): symbol {
    this.clear();
    const submission = Symbol();
    this.latest = { kind: "submitting", submission, callId };
    return submission;
  }

  finishSubmission(
    submission: symbol,
    executionId?: string,
  ): SequenceImageSelection | undefined {
    const latest = this.latest;
    if (latest.kind !== "submitting" || latest.submission !== submission)
      return undefined;
    if (executionId === undefined) {
      this.latest = { kind: "empty" };
      return undefined;
    }
    const selection = { executionId };
    this.latest = { kind: "selected", selection, callId: latest.callId };
    return selection;
  }

  selection(): SequenceImageSelection | undefined {
    return this.latest.kind === "selected" ? this.latest.selection : undefined;
  }

  cache(
    selection: SequenceImageSelection,
    history: ApiSchemas["SequenceCameraHistory"],
  ): void {
    const latest = this.latest;
    if (latest.kind !== "selected" || latest.selection !== selection) return;
    const decoded: SequenceImageHistory = {
      callId: latest.callId,
      missedSamples: history.missed_samples,
      truncated: history.truncated,
      images: history.images.map((image) => {
        const [started, finished] = image.frame.retrieved_between_unix_seconds;
        if (started === undefined || finished === undefined)
          throw new Error("Sequence image is missing retrieval times");
        return {
          camera: image.camera,
          jpeg: Uint8Array.from(atob(image.frame.jpeg_base64), (byte) =>
            byte.charCodeAt(0),
          ),
          retrievedBetweenUnixSeconds: [started, finished],
          elapsedSeconds: image.elapsed_seconds,
          boundary: image.boundary,
        };
      }),
    };
    const remaining =
      Math.min(300, Math.max(0, history.expires_in_seconds)) * 1000;
    latest.cached?.expiry.interruptUnsafe();
    if (remaining === 0) {
      delete latest.cached;
      return;
    }
    const expiry = Effect.runFork(
      Effect.sleep(remaining).pipe(
        Effect.andThen(
          Effect.sync(() => {
            if (latest.cached?.expiry === expiry) delete latest.cached;
          }),
        ),
        withUnrefTimers,
      ),
    );
    latest.cached = {
      expiresAt: performance.now() + remaining,
      expiry,
      history: decoded,
    };
  }

  snapshot(): SequenceImageHistory | undefined {
    const latest = this.latest;
    if (latest.kind !== "selected") return undefined;
    if (latest.cached && latest.cached.expiresAt <= performance.now()) {
      latest.cached.expiry.interruptUnsafe();
      delete latest.cached;
    }
    return structuredClone(latest.cached?.history);
  }
}
