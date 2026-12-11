---
name: rua-sdk
description: Build or troubleshoot applications that use the public Hebbian RUA SDKs for Python, TypeScript, or Rust. Use for programmatic server access, observations, motion, recordings, and model tool loops.
---

# RUA SDK

For an arm assigned in RUA Cloud, start with the
[RUA Cloud Quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#run-a-terminal-agent)
to get the controller URL and bearer credentials. For a self-managed arm,
use the application's configured server URL and authentication.

Use the application's language. Check its installed SDK and server versions,
then select the matching release of the guide and examples.

- [Python](https://github.com/Hebbian-Robotics/rua/blob/main/hebbian_rua/client/README.md)
- [TypeScript](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md)
- [Rust](https://github.com/Hebbian-Robotics/rua/blob/main/sdk/README.md)

Start with a read-only state call to identify arms and cameras. For motion,
adapt the guide's lease lifecycle and check each result before issuing a
dependent command. Validate in [simulation](https://github.com/Hebbian-Robotics/rua/blob/main/docs/simulation.md)
and check physical clearance separately. Retain execution handles. When a
wait times out, reconcile the result before retrying. Use the explicit cancel
operation when the application needs to stop a running job. See
[SDK recovery behavior](https://github.com/Hebbian-Robotics/rua/blob/main/docs/reference.md#sdk-recovery-behavior).

For model loops, start with [Write your own loop](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md).
The application decides when to call the model and terminate. Refresh
observations after motion and pass observation revisions to tool execution
where supported. For media, use the language guide with the
[camera](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md) or
[recording](https://github.com/Hebbian-Robotics/rua/blob/main/docs/recording.md) prerequisites.
