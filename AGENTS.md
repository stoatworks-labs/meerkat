# AGENTS.md — bringing an LLM up to speed on Meerkat

Orientation for an AI assistant (or a new human) picking this project up cold. `CLAUDE.md`
holds the short command reference. This file explains the model and the traps.

## 1. What this is

A desktop app that finds PTZ cameras on the network, including cameras on the wrong subnet and
cameras behind a router, changes their IP settings where the brand allows it, and opens their
built-in web UI. Tauri v2, a React + zustand front end, and a Rust engine with one driver per
brand. No accounts, no telemetry, no cloud.

It is a desktop app and not a web tool because discovery needs raw UDP broadcast, multicast,
mDNS and sockets bound to each interface. A browser can do none of them.

## 2. Layout

```
src/                     React UI: store.ts (zustand), lib/ipc.ts (Tauri or mock), lib/net.ts
src-tauri/src/lib.rs     Tauri commands: a thin layer over the engine, plus its mock-runtime test
src-tauri/crates/
  meerkat-core/          Engine, registry (merge), Driver trait, contexts, net helpers, Http,
                         alias (temporary addresses)
  meerkat-drivers/       panasonic, sony, birddog, vhd, onvif, ndi (+ udp/util helpers);
                         logins.rs and firmware.rs, the catalogue rows
  meerkat-sim/           Simulated cameras for every protocol, and tests/e2e.rs
  meerkat-cli/           The engine from a terminal (binary meerkat-cli)
docs/drivers.md          How to add a brand
```

## 3. How a scan works

1. **Legs.** For each chosen interface the engine makes a leg: bind to that interface's address,
   pin to its index, and send to 255.255.255.255 and the interface's directed broadcast. If the
   user listed routed subnets, a `routed` leg also sends to their directed broadcasts.
2. **Phase 1.** Every enabled driver's `discover` runs at once over the legs. Panasonic (Easy
   IP) and Sony (IP Setup) are layer-2 broadcasts, so they hear a camera whatever its address.
   NDI is mDNS. ONVIF is WS-Discovery multicast, and its answers are unicast, so it misses
   cameras on the wrong subnet. VHD is multicast.
3. **Routed sweep.** For each routed range, every driver with `can_probe` sweeps it by unicast.
4. **Phase 2 (enrichment).** Rows owned by a low-priority driver (<50) and seen only over mDNS
   are probed by the vendor drivers whose vendor matches, or by all of them if the vendor is
   unknown. That is how an NDI sighting becomes a BirdDog row with API access.
5. **Merge** (registry.rs). A report with a MAC absorbs an `ip:` row at the same address. A
   report without a MAC attaches to the row at its IP. The higher-priority driver owns the row,
   and an equal-priority driver cannot steal it. Every sighting is kept in `seen`.
6. **Reach.** Local (inside an interface's subnet), Routed (answered a unicast probe across a
   router), Mismatch (heard at layer 2 on an interface whose subnet it is outside), or Unknown.
   A unicast sighting counts as Routed only when its `via` is a routed range, not an interface
   name: phase 2 probes go out of an interface, and must not turn a Mismatch row into Routed.

### Temporary addresses (alias.rs)

A Mismatch camera that only talks HTTP can be reached by giving the interface that heard it a
second address in the camera's subnet. `alias::plan` picks one (the camera's subnet clamped to
/24–/30, from the top down, skipping .254, .1, the camera, its gateway and every camera in the
table). `alias::check` refuses a bad prefix, an interface name that is not plain, a network or
broadcast address, and any overlap with a subnet an interface is already on.
`Engine::add_alias` runs it through an `AliasBackend`: `SystemAliases` runs `ifconfig … alias`
through an administrator prompt (macOS), `ip addr add` through `pkexec` (Linux) or
`New-NetIPAddress -SkipAsSource -PolicyStore ActiveStore` through an elevated PowerShell
(Windows); none of them survive a restart. The sandbox gets `NoAliases`, which changes nothing,
and adds the alias to `sim0`'s list instead.

- Aliases are left out of the scan legs, so a layer-2 write is not sent twice, but they are in
  `interfaces()`, so reach sees them. `refresh_reach` recomputes every row after a change.
- The app removes every alias on exit (`RunEvent::Exit`), and `set_demo` refuses to switch
  while any exist.
- The system commands are checked as strings in the unit tests. They have not yet been run on
  a real interface.

### Recovery tools

`DriverInfo::recovery` names a vendor's own tool for a camera nothing can reach (BirdDog
Neuralyzer). The UI shows its steps and a link, then watches: repeated scans with every default
driver, plus a unicast probe of `fallback`, for up to five minutes, listing that vendor's cameras
that are new or at a new address. Meerkat does not speak the tool's protocol: it is not
published.

Writes go through `Engine::write_network`, which checks caps, validity, DHCP support, address
clashes and reachability before calling the driver. Then `Engine::verify` rediscovers the
camera at its new address in the same row.

### The catalogue (catalog.rs)

Factory logins and firmware download pages are tables, not driver code. `catalog.rs` holds the
shape and `pick`, the one matching rule. The rows are `meerkat-drivers` `logins.rs` and
`firmware.rs`, because the core knows no brand. `Engine::new(drivers, catalog)` takes them, and
`absorb` sets `Camera::catalog` (matched ids, and whether they are exact or a brand hint) on
every camera it records. The UI fetches the full tables once (the `catalog` command) and draws
rows by id. `open_web_ui` takes a `path` only if a firmware row names it.

Every row has sources: see docs/drivers.md for the rules. Nothing in the catalogue touches a
camera. **Never make Meerkat try a login on its own**: Sony's FR7 locks an address out for 60
seconds after 8 wrong passwords, and others do worse. Meerkat links to firmware but never
downloads or hosts it.

### Firmware install

A driver with `info().firmware` (only ONVIF so far) can send a firmware file the user chose.
`absorb` sets `Camera::firmware_via` to the owning driver if it has one, else the first such
driver in `seen`, so a camera an NDI or vendor driver owns but ONVIF also answered gets it. `Engine::check_firmware` only reads. `Engine::install_firmware` refuses while a
scan runs, an empty file or one over 1 GiB (`MAX_FIRMWARE`), a Mismatch camera, and any camera
whose `check_firmware` does not accept. Then the driver sends it, the engine waits the time the
camera gave (`settle_ms`), `verify` finds it again (3× that, between 5 and 30 minutes), and
`check_firmware` reads the version once more. `InstallReport` carries before and after: only a
changed version is called a success.

The invariants:

- **Never automatic.** An install starts only from the user's explicit yes: the dialog's tick
  box and button, or the CLI's `--yes`. Nothing retries an install.
- **Only to the camera's own address.** ONVIF's `UploadUri` keeps its port and path, but the
  host is always `cam.ip` (`onvif::upload_target`), and HTTPS is refused: a camera cannot point
  the file at another machine.
- **The file crosses the IPC boundary once.** `firmware_stage` takes it as the raw request body
  and holds it; `firmware_install` takes it by token, so the same send cannot run twice from
  one choice. Progress goes out as `meerkat://install` events, `{ id, stage: { kind, … } }`.
- Meerkat never supplies, downloads or mirrors firmware: the user brings the maker's file.

## 4. The sandbox (demo mode), and why `ctx.to()` matters

`Engine::sandboxed(drivers, catalog, Sandbox)` replaces the interface list with the simulator's `sim0`
(192.168.10.20/24), binds every socket to 127.0.0.1, overrides discovery ports through the port
map, and rewrites every destination through a `Route`:

- loopback passes through;
- 255.255.255.255, sim0's broadcast and multicast groups go to the responders on 127.0.0.1;
- a camera's address and HTTP port go to that camera's own listener, wherever it has moved to;
- **anything else goes to a closed "dead" port.**

So demo mode cannot reach the network, **provided every driver addresses its datagrams with
`ctx.to(ip, port)` / `op.to(ip, port)` and its HTTP through `ctx.http`**. `Http` rewrites URLs
through the same route, and `Engine::browser_url` does it for Open web UI. A driver that calls
`SocketAddrV4::new(ip, port)` for a destination breaks that guarantee.

## 5. Brand facts that shape the code

- **Panasonic Easy IP:** a write is mode 03 (set) then 02 (confirm), by MAC. Cameras take it only
  in the first 20 minutes after power-on, unless the camera is set to unlimited. No DHCP.
  UE160-generation cameras with authentication on use an RSA variant that is not implemented.
- **Sony IP Setup:** `ENQ:network` broadcast on 52380, then a set by MAC. `WRITE:off` in the
  reply means the camera has locked it (BRC-AM7 and FR7 lock 20 minutes after power-on). The name
  is at most 8 characters.
- **BirdDog:** found through NDI and confirmed on :8080. X-series and MAX (firmware 6.x) take
  `/EthSetup` and then a reboot. P-series and converters (5.5.x) have no network API: they get
  a web UI link only, and a camera lost at an unreachable address goes to Neuralyzer.
  Out of the box a BirdDog uses DHCP, falling back to 192.168.100.100.
- **ONVIF:** UsernameToken digest. It needs the camera's login for both reads and writes.
  Firmware (Core 26.06 §8.3.9): `GetServiceCapabilities` says `HttpFirmwareUpgrade="true"` on
  `System` if it takes a file; `StartFirmwareUpgrade` returns `UploadUri`, `UploadDelay` and
  `ExpectedDownTime` (xs:durations); the file goes as `application/octet-stream` by HTTP POST,
  with HTTP digest (§5.9.1). 415 means a file it does not take, 500 a device error. The camera
  keeps its network settings and logins. `UpgradeSystemFirmware` (SOAP MTOM) is deprecated and
  not used.
- **VHD (PTZOptics):** discovery only, because the set dialect is unverified.
- **NDI:** sources at this computer's own addresses are skipped (its own NDI outputs).

## 6. Traps

- The CLI binary is `meerkat-cli`. The app binary is `meerkat`, and naming them the same breaks
  `cargo build`.
- The simulator's Panasonic SET is idempotent: a repeated SET must not re-arm the pending change
  after the confirm has applied it, or readdress tests flake.
- Commands that take an `AppHandle` are generic over `R: Runtime`, so the mock-runtime test can
  drive them. Keep them that way.
- `src-tauri/Info.plist` carries `NSLocalNetworkUsageDescription`. Without it macOS 26
  silently denies a Finder-launched app all LAN traffic, and every camera looks absent. It
  never shows in development, because a process started from Terminal inherits Terminal's
  permission. Check a built bundle with `plutil -p Meerkat.app/Contents/Info.plist`.
- `crates/permissions` is vendored from av-launcher (don't edit it here). `run()` calls it to
  ask for local network access at launch, except in the demo.
- `Http::upload` sends a GET before the POST to collect the digest challenge, so a large file
  is not sent once just to be told 401. The ONVIF driver gives the POST 120 s plus a second
  per 200 kB.
- The simulator's cameras drop every connection, and leave WS-Discovery unanswered, while
  `down_until` runs after a firmware install: that is what makes the engine's wait real.
- The app raises its file-descriptor limit at start. A /22 sweep holds a socket per in-flight
  probe per driver, and macOS starts apps at 256.
- **Nothing has been run against a real camera.** Treat every driver as written from documents
  until a bench test says otherwise. Read before you write, and never write to a camera on a
  live show.
