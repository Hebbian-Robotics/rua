import { McapWriter, TempBuffer } from "@mcap/core";

export async function finishRecording(writer: McapWriter, logTime: bigint) {
  const channelId = await writer.registerChannel({
    topic: "/recording/status",
    schemaId: 0,
    messageEncoding: "json",
    metadata: new Map(),
  });
  await writer.addMessage({
    channelId,
    sequence: 0,
    logTime,
    publishTime: logTime,
    data: new TextEncoder().encode(JSON.stringify({ status: "complete" })),
  });
  await writer.end();
}

export async function finalizedRecording(bytes: Uint8Array, logTime: bigint) {
  const recording = new TempBuffer(bytes);
  const writer = await McapWriter.InitializeForAppending(recording, {});
  await finishRecording(writer, logTime);
  return recording;
}

// CONSTRAINT: The test recordings fit in one HTTP page.
export function recordingResponse(request: Request, recording: TempBuffer) {
  const bytes = recording.get();
  if (request.method === "HEAD")
    return new Response(null, {
      headers: { "Content-Length": String(bytes.length) },
    });
  if (request.headers.get("Range") !== `bytes=0-${bytes.length - 1}`)
    return new Response(null, { status: 416 });
  return new Response(bytes.slice(), {
    status: 206,
    headers: { "Content-Range": `bytes 0-${bytes.length - 1}/${bytes.length}` },
  });
}
