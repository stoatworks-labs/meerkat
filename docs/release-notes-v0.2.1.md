On a Mac, Meerkat now checks for local network access when it starts and asks for it if it is missing.

- If you refused it, a reminder at the next launch says where to turn it on. Without it, every camera looks absent.
- The demo cameras don't need the permission, so the demo doesn't ask.
- Built on Tauri 2.13, with routine dependency updates.

**Still a beta.** No real camera has had its address changed by Meerkat yet, and none has been sent a firmware file. The drivers are tested against the simulator built into the app.

The Windows installer is not code-signed, so SmartScreen will warn: choose **More info → Run anyway**.

The [user guide](https://github.com/stoatworks-labs/meerkat/blob/main/docs/USER-GUIDE.md) covers every control.

**Full changelog**: https://github.com/stoatworks-labs/meerkat/compare/v0.2.0...v0.2.1
