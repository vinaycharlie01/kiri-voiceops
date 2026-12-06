# Kiri VoiceOps

> **Your server breaks. Kiri calls you. You talk. Kiri fixes it.**

Kiri VoiceOps is a voice-first operations agent inside the Kai desktop app.
It watches Docker, detects real failures, investigates them from real
container data, phones the owner, talks with them in Kannada, English or
both, and fixes the problem only with their explicit approval. Then it
proves the fix worked.

```mermaid
flowchart LR
    A["🐳 Docker failure"] --> B["🔍 Investigation"]
    B --> C["📞 Outbound call"]
    C --> D["🎙️ Live conversation"]
    D --> E{"✅ Owner approval"}
    E -- "yes / PIN" --> F["🔄 Docker recovery"]
    E -. "no / unclear" .-> D
    F --> G["✔️ Verification"]
    G -- "result spoken" --> D
```

Everything is Rust: the agent, the Docker client, the Gemini and Twilio
integrations, audio, storage, the GPUI desktop and the demo controls.

| Dashboard | Incidents |
|---|---|
| ![Dashboard](images/voiceops-dashboard.png) | ![Incident](images/voiceops-incidents.png) |
| **Voice** | **Phone** |
| ![Voice](images/voiceops-voice.png) | ![Phone](images/voiceops-phone.png) |

Screenshots of the app on Linux against a real Docker engine during the demo failure, before Gemini and Twilio keys were added (so voice and calls show as not configured).

## Architecture

VoiceOps extends Kai's existing hexagonal architecture. The architecture
tests in `crates/testkit/tests/architecture.rs` enforce the layering.

```mermaid
flowchart TB
    subgraph Driving["Driving adapters (inbound)"]
        UI["Web dashboard (server)<br/>Dashboard · Voice · Phone · Incidents"]
        TWIN["kai-adapter-twilio<br/>/twilio/status (signed)<br/>/twilio/media (WebSocket)"]
        AST_IN["kai-adapter-asterisk<br/>AudioSocket listener"]
    end

    subgraph App["kai-application::voiceops (std only)"]
        DET["Detection"] --> INV["Investigation"] --> NOTIFY["Phone notifier"]
        CONV["Conversation agent<br/>one agent for desktop + phone"]
        TOOLS["Tools"]
        GUARD{"Safety guard<br/>approvals · restrictions · roles · PIN"}
        EXEC["Executor<br/>execute + verify"]
        CONV --> TOOLS --> GUARD --> EXEC
    end

    subgraph Domain["kai-domain::voiceops (std only)"]
        ENT["Incident · ApprovalRequest · Restriction<br/>CallRecord · AuditEvent · AudioChunk<br/>ToolSpec / ToolValue"]
        PORTS["Ports (traits)"]
    end

    subgraph Driven["Driven adapters (outbound)"]
        DOCK["kai-adapter-kiri<br/>Docker Engine API<br/>events · inspect · logs · stats<br/>start / stop / restart"]
        GEM["kai-adapter-gemini<br/>Gemini Live"]
        TWOUT["kai-adapter-twilio<br/>Calls REST"]
        ASTOUT["kai-adapter-asterisk<br/>ARI (originate calls)"]
        SQL[("kai-adapter-sqlite<br/>history · audit")]
    end

    UI --> CONV
    TWIN -- "PhoneCallGateway" --> CONV
    AST_IN --> CONV
    App --> Domain
    PORTS -. "implemented by" .-> Driven
    DET -. "events" .- DOCK
    EXEC --> DOCK
    CONV <--> GEM
    NOTIFY --> TWOUT
    NOTIFY --> ASTOUT
    EXEC -.-> SQL
```

| Layer | Where | What |
|---|---|---|
| Domain | `crates/domain/src/voiceops/` | Entities, state machines (incident stages), safety rules, ports. No dependencies. |
| Application | `crates/application/src/voiceops/` | Detection, investigation, the safety guard, execution and verification, the shared conversation orchestrator, phone notification, desktop voice, `VoiceOpsService`. |
| Docker | `crates/adapters/docker` | The existing Kiri engine adapter, extended with diagnostics (logs, stats, health, restart count). It works with any Docker-compatible socket. |
| Gemini | `crates/adapters/gemini` | `VoiceModel` over the [`gemini-live`](https://crates.io/crates/gemini-live) crate (jacoblincool/gemini-live-rs). |
| Twilio | `crates/adapters/twilio` | Outbound calls, signed callbacks, bidirectional Media Streams, μ-law codec. |
| Audio | (removed: the web dashboard uses the browser microphone) | cpal (CoreAudio on macOS). |
| Storage | `crates/adapters/sqlite` | Incidents, calls, approvals, restrictions and the audit trail. |
| UI | `crates/server/src/pages.rs` | GPUI screens using Kai's theme tokens and components. |
| Composition | `crates/bootstrap/src/lib.rs` | Reads settings and wires the adapters. |

### How a phone incident flows

1. **Detect.** The monitor follows Docker `/events`. For a `die`, `oom` or
   `health_status: unhealthy` event it inspects the container (exit code,
   restart count, OOM flag, health). The detector keeps a sliding window per
   container. One crash opens a WARNING. Reaching the restart threshold, an
   OOM kill, or an unhealthy critical container makes it CRITICAL. Later
   signals become evidence on the *same* incident, so there are no
   duplicates. A container that was stopped on purpose, exited cleanly
   (code 0), or is being restarted by Kiri itself is ignored. A cooldown
   follows each closed incident.
2. **Investigate.** Kiri gathers inspection, the last 80 log lines (secrets
   redacted), stats, recent events and every other container's state. It
   splits *facts* (from Docker) from *hypotheses* (inferred). A dependency
   named in the logs is checked against its real container, so a healthy
   PostgreSQL is reported as healthy rather than blamed.
3. **Call.** The calling policy checks: enabled, configured, severity at or
   above `KIRI_CALL_MIN_SEVERITY`, one call at a time, per-container
   cooldown, and attempts under `KIRI_MAX_CALL_ATTEMPTS`. Twilio gets inline
   TwiML: `<Connect><Stream url="wss://…/twilio/media">` with the call's ID
   and a 256-bit single-use token as stream parameters. Busy, no-answer and
   failed calls are retried after `KIRI_CALL_RETRY_SECONDS` until the
   attempts run out. The incident then shows *call failed*. It is never
   marked notified without provider confirmation.
4. **Talk.** When the stream connects, the token is checked (constant time,
   single use) and the conversation starts. Twilio's μ-law 8 kHz audio is
   decoded to PCM16 and sent to Gemini (the Live API resamples input).
   Gemini's 24 kHz PCM is low-pass filtered, decimated to 8 kHz, μ-law
   encoded and sent back in 20 ms frames. When the owner talks over Kiri,
   Gemini signals `interrupted` and Kiri sends Twilio `clear`.
5. **Approve.** The model can only *request* changes. `restart_container`
   returns a read-back ("I am going to restart payment-service only.
   PostgreSQL will not be modified. Do you approve?"). The owner's answer is
   taken from Gemini's input transcription *after* the read-back and
   classified in Rust: a Kannada/English lexicon, where anything with a "no"
   in it, or anything unclear, is not a yes. The keypad also works (1
   approve, 2 deny). Approvals belong to one conversation, expire after
   `KIRI_APPROVAL_TTL_SECONDS`, are voided by a newer request, are cancelled
   when the call drops, and execute exactly once.
6. **Execute and verify.** Restrictions and state are re-checked against the
   container as it is now. The action runs through Kai's existing
   `ContainerService`. Then Kiri inspects repeatedly until the container is
   running, healthy (when it has a health check) and stable, or the time
   runs out. Only that verdict is reported, honestly in both cases.
7. **Record.** Every step is in the audit trail with incident, call,
   conversation and approval IDs. Latencies are measured from stored
   timestamps.

The desktop **Voice** screen uses the same conversation, tools, guard and
audit. Only the channel differs (microphone and speakers, plus
Approve/Deny buttons for that session's pending approvals).

## Tools the model can use

| Tool | Effect |
|---|---|
| `get_incident`, `list_containers`, `inspect_container`, `get_container_logs`, `get_container_stats`, `get_container_health`, `get_docker_events`, `list_restrictions` | Read-only, run directly |
| `restart_container`, `start_container`, `stop_container` | **Request approval only**: returns the read-back (with affected dependencies) and an `approval_id`; checks the caller's role, and marks destructive ones as needing the owner PIN |
| `confirm_action` | After the owner answers: Rust classifies the answer, executes, verifies and returns the verified result |
| `add_restriction` | Records "don't touch X", "don't stop anything", "only X" or read-only, for the incident on every channel |
| `end_conversation` | Ends the call after the goodbye has played (Twilio mark echo) |

There is no shell, exec, remove or kill tool. Unknown tools are refused.

## Dependencies, access control and cost

**Service dependencies.** Kiri reads Docker Compose's own labels
(`com.docker.compose.depends_on`, `com.docker.compose.service`). The
investigation reports the health of every service the failing one depends
on, and flags an unhealthy one as the likely root cause (fix it first). It
also names the services that depend on the failing one (impact). Every
approval read-back says what else the action touches: "inventory-service
depends on it and may lose its connection for a moment", "Stopping it will
break …", or "It depends on postgres, which is down, so this may not fix it".

**Roles.** Each channel has a role: `viewer` (investigate only),
`operator` (restart, start), `owner` (everything). By default the phone is
`operator` and the desktop `owner`; `stop` needs `owner` and can never be
configured lower. Viewers are refused, and so is a desktop user below an
operation's role.

**Destructive actions by phone need the owner PIN.** For `stop`, or
anything above the phone's role, the read-back asks for the owner PIN
(`KIRI_OWNER_PIN`) typed on the keypad, then `#`. A spoken or pressed "yes"
leaves the approval pending. The PIN never reaches the model or the logs.
It is compared in constant time, and after `KIRI_MAX_PIN_ATTEMPTS` wrong
entries the approval is denied. Every wrong entry is a `security.rejected`
audit event. Without a PIN configured, destructive actions can only be
approved from the desktop.

**Cost per incident.** Kiri measures each incident's connected call time,
the audio streamed to and from the voice model, and its tool calls. It turns
them into an estimate with `KIRI_COST_*` per-minute rates. The Incidents tab
shows it, the model can say it (`get_incident` → `cost_estimate`), and each
conversation's audit line records its usage.

## Setup

### 1. Credentials

```bash
mkdir -p ~/.kiri
```

```bash
cp deploy/demo/voiceops.env.example ~/.kiri/voiceops.env
```

```bash
chmod 600 ~/.kiri/voiceops.env
```

Fill in `GEMINI_API_KEY`, the `TWILIO_*` values, `KIRI_OWNER_PHONE_NUMBER`,
`KIRI_OWNER_NAME` and `KIRI_PUBLIC_BASE_URL`. Kai warns if the file is
readable by others. Environment variables override the file. Secrets are
never logged. Anything missing only disables that feature: without Gemini
there is no voice, without Twilio there are no calls, and monitoring and
investigation still run.

With a Twilio trial account you can only call numbers verified in the
Twilio console, and calls start with a short trial message.

### 2. Expose the webhook server (Twilio must reach it)

Kai listens on `KIRI_TWILIO_LISTEN` (default `127.0.0.1:8787`). Twilio
cannot reach localhost, so use an HTTPS tunnel that supports WebSockets,
for example:

```bash
cloudflared tunnel --url http://127.0.0.1:8787
```

or

```bash
ngrok http 127.0.0.1:8787
```

Put the printed `https://…` URL in `KIRI_PUBLIC_BASE_URL`. Only
`/twilio/status`, `/twilio/media` and `/health` are served. Status callbacks
must carry a valid `X-Twilio-Signature`. Media streams must present their
call's single-use token (and a valid signature when Twilio sends one).
Keep the listener on 127.0.0.1 so only the tunnel reaches it.

### 3. Docker

Kai uses Kiri's engine by default. To use Docker Desktop, Colima or
OrbStack instead, set `KIRI_DOCKER_ENDPOINT=unix:///var/run/docker.sock`
or pass `--socket`.

### 4. Run

```bash
docker compose up -d --build
```

The dashboard is at <http://localhost:8080>. Logs: `docker compose logs -f server`.
History is stored in the `voiceops-data` volume (`/data/voiceops.db`).

### 5. Or: a self-hosted phone with Asterisk (no Twilio)

Kiri can call a softphone app instead of a phone number, through an
Asterisk PBX running in a container. It costs nothing and needs no account.
The phone and the computer must be on the same network (Wi-Fi or hotspot).

```mermaid
flowchart LR
    K["🦀 Kiri"] -- "ARI (HTTP)<br/>originate call" --> A["☎️ Asterisk"]
    A -- "SIP / RTP" --> L["📱 Linphone on your phone"]
    A <-- "AudioSocket<br/>8 kHz signed linear, both ways" --> K
```

Kiri originates the call through ARI and follows the channel's state. When
the owner answers, the dialplan runs `AudioSocket(<id>,<kiri>)`: Asterisk
streams the call audio to Kiri. `<id>` is 128 random bits per call,
accepted once, so nothing else that reaches the listener can join a call.
The adapter is `crates/adapters/asterisk`.

1. Create `~/.kiri/asterisk.env` (`chmod 600`):

   ```
   EXTERNAL_IP=<this computer's Wi-Fi IP, from: ipconfig getifaddr en0>
   SIP_PASSWORD=<a password for the softphone>
   ARI_PASSWORD=<a password for Kiri>
   ```

2. Start Asterisk:

   ```bash
   docker compose -f deploy/demo/asterisk/docker-compose.yml up -d
   ```

3. In `~/.kiri/voiceops.env` set `KIRI_TELEPHONY=asterisk` and
   `KIRI_ASTERISK_ARI_PASSWORD` (the `ARI_PASSWORD` above).
4. On the phone, install **Linphone**, choose *Use SIP account*: username
   `owner`, the `SIP_PASSWORD`, domain `EXTERNAL_IP`, transport UDP or TCP.
   Allow the microphone, and keep the app open while you wait for the call.

Network test without Kiri: an echo call (`context=kiri-echo`) plays a
prompt and repeats your voice. If Kiri talks but cannot hear you, check the
softphone's microphone permission first.

## Demo

```bash
docker compose -f deploy/demo/docker-compose.yml up -d
```

```bash
docker compose exec server kiri-demo status
```

1. Start Kai and check the header: **Docker monitoring** is green.
   Optionally set `KIRI_CALL_ENABLED=true` (or switch calls on in the
   **Phone** tab).
2. Trigger the failure:

   ```bash
   docker compose exec server kiri-demo trigger
   ```

   payment-service really crashes with `database connection timeout` and
   Docker restarts it four times, then gives up. PostgreSQL stays healthy.
3. Kiri detects the failure (WARNING, then CRITICAL), investigates, and the
   **Incidents** tab shows facts, hypotheses, logs and the timeline.
4. Your phone rings. Answer: Kiri introduces the problem. Then, for example:
   - "Yes, heli." Kiri explains, using real numbers.
   - "Logs check maadu." Kiri reads the real logs.
   - "PostgreSQL touch maadbeda." Kiri records the restriction. Asking it to
     restart postgres is now refused by Rust, which is the safety demo.
   - "Restart payment-service." Kiri reads back the exact action; answer
     "Haudu" (or press 1).
   - Kiri restarts it, verifies "running, healthy" and says so.
5. The dashboard shows the whole timeline, latencies and audit trail. They
   are still there after a restart of Kai.

Reset for another run:

```bash
docker compose exec server kiri-demo restore
```

`trigger --hard` makes every start fail. Kiri then reports that recovery
failed, with the reason, instead of claiming success.

The same flow works on the desktop without a phone: **Voice** tab →
microphone → "Kiri, server alli yenu problem ide?".

## Security notes

- **Docker socket:** access to it is root-equivalent on the host. Never
  expose it over a network. VoiceOps only reaches it locally and can only
  restart, start or stop. Use `KIRI_ALLOWED_OPERATIONS`,
  `KIRI_PROTECTED_CONTAINERS` and `KIRI_MONITORED_CONTAINERS` to narrow
  this further.
- **The AI never executes.** The model's requests go through
  `kai-application::voiceops::safety::Guard`, which re-validates
  everything, at request time and again at execution.
- **Inbound requests:** callbacks are HMAC-SHA1 signature-checked. Media
  streams need a per-call single-use token, compared in constant time and
  burned on the first attempt. Message sizes are bounded.
- **Data minimisation:** inspections never include environment variables.
  Logs are capped (100 lines for the model, 400 characters per line) and
  credential-like values are redacted. Phone numbers are masked
  everywhere except the call request itself.
- **Bounded resources:** every audio queue is bounded and drops audio
  rather than growing. History tables and in-memory views are capped.

## Tests

```bash
cargo test -p kai-domain -p kai-application -p kai-testkit -p kai-adapter-kiri
```

```bash
cargo test
```

The whole workflow against a real engine and the demo (opt-in). Only the
model's side of the conversation and the telephony provider are scripted:

```bash
docker compose -f deploy/demo/docker-compose.yml up -d
```

```bash
KAI_TEST_KIRI_SOCKET=/var/run/docker.sock KAI_TEST_DEMO_DIR=$PWD/demo/voiceops cargo test -p kai-adapter-kiri --test voiceops_real_docker -- --nocapture
```

Real Gemini audio and real Twilio calls need your credentials, a tunnel and
a phone. Test them with the steps above, starting with **Phone → Test call**.
