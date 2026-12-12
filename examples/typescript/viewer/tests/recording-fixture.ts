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
