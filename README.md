# Kiri VoiceOps

> **Your server breaks. Kiri calls you. You talk. Kiri fixes it.**

Kiri VoiceOps is a voice-first operations agent written in Rust.
1. It watches Docker and detects real failures.
2. It investigates them from real container data, including the services they depend on.
3. It phones the on-call engineer and talks with them in whatever language they speak (Kannada, English, Hindi, mixed…), switching when they switch, including when they interrupt mid-sentence.
4. It fixes the problem only with their explicit approval, then verifies the fix.

## Architecture flow

```mermaid
flowchart TD
    subgraph Docker["🐳 Docker host"]
        C["Containers<br/>(payment, inventory, postgres…)"]
        API["Docker Engine API<br/>events · inspect · logs · stats"]
        C --> API
    end

    subgraph Kiri["🦀 Kiri VoiceOps server (Rust)"]
        DET["1 · Detect<br/>crash loop · OOM · unhealthy<br/>WARNING / CRITICAL incident"]
        INV["2 · Investigate<br/>logs (secrets redacted), stats,<br/>dependencies → facts vs hypotheses"]
        POL{"3 · Call policy<br/>severity · cooldown · attempts"}
        CONV["4 · Conversation agent<br/>one agent for phone + browser"]
        GUARD{"5 · Safety guard<br/>role · restrictions · state<br/>read-back + approval / PIN"}
        EXEC["6 · Execute<br/>restart · start · stop"]
        VER["7 · Verify<br/>running · healthy · stable"]
        DB[("SQLite<br/>incidents · calls · audit · cost")]
    end

    subgraph Voice["🎙️ Voice channels"]
        GEM["Gemini Live<br/>real-time speech"]
        TEL["Asterisk / Twilio<br/>phone call"]
        WEB["Web dashboard<br/>Dashboard · Voice · Phone · Incidents"]
    end

    OWNER(["👤 On-call engineer"])

    API -- "die / oom / unhealthy" --> DET
    DET --> INV --> POL
    POL -- "call" --> TEL
    TEL <--> OWNER
    WEB <--> OWNER
    TEL <--> CONV
    WEB <--> CONV
    CONV <--> GEM
    CONV -- "tool request" --> GUARD
    GUARD -- "approved" --> EXEC
    GUARD -. "denied / unclear" .-> CONV
    EXEC --> API
    EXEC --> VER
    VER -- "result" --> CONV
    DET & INV & GUARD & EXEC & VER -.-> DB
```

> The model never executes anything itself: every action goes through the
> Rust safety guard, needs explicit approval (owner PIN for destructive
> actions), and is verified against Docker before success is reported.

## Quick start

You need Docker with Compose, a [Gemini API key](https://aistudio.google.com/apikey),
and the free **Linphone** app on a phone that is on the same Wi-Fi as this computer.

```bash
cp .env.example .env        # fill in the "Required" section
docker compose up -d --build
```

- **Dashboard:** <http://localhost:8080>. It has four tabs: Dashboard, Voice, Phone and Incidents.
- **Phone:** in Linphone, add a SIP account with username `owner`, your `SIP_PASSWORD`, domain = your `EXTERNAL_IP`, and transport UDP. Allow the microphone and keep the app open.
- **Talk from the browser:** open the **Voice** tab and click the mic.

### Run the demo

```bash
docker compose exec server kiri-demo trigger    # payment-service starts crash-looping
```

Kiri detects the failure, investigates and calls your phone. You can try:

| Say | Kiri |
|---|---|
| *"Server alli enu problem ide?"* | explains the failure, with its dependencies |
| *"Logs check maadu"* | reads the real logs |
| *"Postgres touch maadbeda"* | records a restriction; postgres is now off-limits |
| *"Inventory service stop maadu"* | asks for the **owner PIN** on the keypad (a spoken yes isn't enough) |
| *"Payment service restart maadu"* → *"Haudu"* | restarts it and verifies it is healthy |
| *"Ee incident ge eshtu kharchu aaytu?"* | says the incident's cost |

To reset: `docker compose exec server kiri-demo restore`. To stop everything: `docker compose down`.

## Architecture (hexagonal)

```
crates/
├── domain/        kai-domain        entities, rules, ports — std only
├── application/   kai-application   use cases: detection, investigation, safety
│                                    guard, conversation, phone, cost
├── adapters/
│   ├── docker/    kai-adapter-kiri      Docker Engine API (events, inspect, logs…)
│   ├── gemini/    kai-adapter-gemini    Gemini Live (real-time voice)
│   ├── asterisk/  kai-adapter-asterisk  self-hosted phone calls (ARI + AudioSocket)
│   ├── twilio/    kai-adapter-twilio    phone calls through Twilio
│   └── sqlite/    kai-adapter-sqlite    history and audit trail
├── bootstrap/     composition: settings → adapters → service
├── server/        the agent + web dashboard (axum, pages rendered in Rust)
├── demo-cli/      kiri-demo: trigger / restore the demo failure
└── testkit/       fakes + architecture tests that enforce the layering
deploy/
├── asterisk/      the phone server's image and config
└── demo/          the demo services Kiri watches
```

Dependencies only point inward: the domain depends on nothing, adapters
implement the domain's ports, and only `bootstrap` and the binaries wire
adapters together. `crates/testkit/tests/architecture.rs` checks this on
every `cargo test`.

## Safety

- **The AI never executes.** The model can only *request* changes. Rust
  checks every request:
  - the caller's role (viewer / operator / owner)
  - the owner's restrictions
  - the container's current state
- **Approvals:** each approval is a read-back of the exact action and its
  impact on dependent services, followed by an explicit yes.
- **Destructive actions** (stop) by phone need the **owner PIN** typed on the
  keypad. The PIN never reaches the model or the logs, and wrong entries
  are audited and lock the action.
- **Verification:** every action is verified against Docker before Kiri reports
  success.
- **Audit trail:** everything is recorded, including the cost of each incident.

More: [docs/voiceops.md](docs/voiceops.md).

## Development

```bash
cargo test                       # unit, workflow and architecture tests
cargo run -p kiri-voiceops-server -- --socket /var/run/docker.sock
```
