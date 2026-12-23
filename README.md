# Discord AI Bot

A self-hosted Rust service that answers direct bot mentions and authorized DMs and posts scheduled updates in Discord. It uses the OpenAI Responses API and calls MCP tools according to dashboard permissions. The authenticated dashboard and bot ship in one binary and support SQLite and PostgreSQL.

## Run locally

Invite the existing Discord application with **View Channel** and **Send Messages** in the intended channels. Grant **Read Message History** so the bot can link its answer to the question using Discord’s Reply feature. The bot replies without pinging the author and sends a regular channel message if it lacks that permission. Add **Send Messages in Threads** if needed. See [adding a second Discord server](#adding-a-second-discord-server) for installation and ping-free follow-ups.

The bot adapts common Markdown to Discord at delivery and in prompt previews. Tables become labeled rows, headings use Discord’s supported levels, dividers become spacing, and Markdown images become links. Native formatting such as emphasis, lists, and code blocks is preserved. Long answers are delivered in order across Discord messages. Set `limits.max_reply_chars` to control the length of each message and `limits.max_output_tokens` to control the separate OpenAI budget for reasoning and visible output.

From a Git checkout on macOS or Linux, enter the development shell. The flake pins the 26.05 Darwin branch for Intel Macs and 26.11 for the other supported systems.

```fish
nix develop
cp -n .env.example .env
chmod 600 .env
# Fill in the three required entries in .env.
cargo run --locked
```

Open [the local dashboard](http://127.0.0.1:3030) and sign in with `ADMIN_PASSWORD`. Browser sessions last seven days and survive service restarts. Sign out from the dashboard to end the current session. Existing command-line clients can send HTTP Basic credentials explicitly with the username `admin`. SQLite is the default. To run the packaged build from the dev shell, use `nix run .`. Use `nix flake check` to build the locked package and run its tests.

## Secrets

- **Local development.** Inside `nix develop`, the app loads the gitignored `.env` file as dotenv data. It never sources that file as shell code or prints values. Copy the placeholders in `.env.example`. Exported development variables take precedence. Run the flake from a Git checkout using `.`; an explicit `path:` flake reference can import local files into the Nix store.
- **NixOS deployment.** The module accepts decrypted runtime file paths from sops-nix and passes them to the service with systemd `LoadCredential`. The app reads the credential files at startup. Production never loads `.env` or uses secret environment variables. Keep plaintext out of Nix expressions, TOML settings, service arguments, and the repository. The dashboard renders credential names and never their contents.

Use the same names in both modes. `OPENAI_API_KEY` is a project API key, `DISCORD_BOT_TOKEN` comes from the existing Discord application, and `ADMIN_PASSWORD` should be a unique, strong password. An endpoint that uses a provisioned bearer token gets its own optional `MCP_…` name in the config.

Browser OAuth requires `OAUTH_ENCRYPTION_KEY`, a base64-encoded random 32-byte key. The app encrypts OAuth access and refresh tokens with AES-256-GCM in the selected database. Database dumps carry the encrypted records, so keep a recoverable copy of the key separately in your secret store. Existing private OAuth files are imported and removed after encryption succeeds. Set `legacy_oauth_dir` if those files live outside the original SQLite file’s `.oauth` directory.

## NixOS

Import `discord-ai-bot.nixosModules.default` and the sops-nix NixOS module in the host's flake. Reference sops-managed secrets by path. The source secrets can use the default root owner because systemd loads them on behalf of the service. [sops-nix documentation](https://github.com/Mic92/sops-nix)

```nix
{ config, ... }:
{
  sops.secrets = {
    OPENAI_API_KEY.restartUnits = [ "discord-ai-bot.service" ];
    DISCORD_BOT_TOKEN.restartUnits = [ "discord-ai-bot.service" ];
    ADMIN_PASSWORD.restartUnits = [ "discord-ai-bot.service" ];
  };

  services.discord-ai-bot = {
    enable = true;
    nginxHelper = {
      enable = true;
      domain = "bot.example.org";
      openFirewall = true;
    };
    credentialFiles = {
      inherit (builtins.mapAttrs (_: secret: secret.path) config.sops.secrets)
        OPENAI_API_KEY DISCORD_BOT_TOKEN ADMIN_PASSWORD;
    };
    settings = {
      channels = [{
        guild_id = "111111111111111111";
        channel_id = "222222222222222222";
        label = "#bot-test";
      }];
      mcp.directory = {
        url = "https://lookup.example.invalid/mcp";
        tools.lookup_member = {
          fixed_arguments.directory = "public";
          result_fields = { name = "/name"; status = "/membership/status"; };
        };
      };
    };
  };

  security.acme = {
    acceptTerms = true;
    defaults.email = "operator@example.org";
  };
}
```

Point the dashboard DNS name at the nginx host and make ports 80 and 443 reachable for ACME and HTTPS. The helper redirects HTTP to HTTPS, keeps the bot HTTP listener on loopback, and sets the OAuth public origin automatically. For an existing NixOS-managed certificate, set `nginxHelper.enableACME = false` and `nginxHelper.useACMEHost` to its certificate name. An existing TLS terminator can also use the HTTP virtual host with ACME disabled and an explicit HTTPS `settings.admin_public_url`. Omit the helper to use the loopback dashboard through an SSH tunnel. The app requires dashboard authentication for the OAuth callback and all controls.

The service stores its default SQLite database in the systemd state directory at `/var/lib/discord-ai-bot`. Basic authentication and a per-process CSRF token protect state-changing forms. Back up SQLite with SQLite’s backup command. From the host configuration checkout, stage changes with `nixos-rebuild test --flake .#HOST` on the intended NixOS host.

### PostgreSQL and backups

Set `database_backend = "postgres"` and supply `DATABASE_URL` as a runtime credential. Use a database dedicated to the bot. For a database over TCP, set `sslmode=verify-full` in the URL. A local PostgreSQL instance can use peer authentication over its Unix socket, with the service and database role both named `discord-ai-bot`.

```nix
{ config, ... }:
{
  services.postgresql = {
    enable = true;
    ensureDatabases = [ "discord-ai-bot" ];
    ensureUsers = [{ name = "discord-ai-bot"; ensureDBOwnership = true; }];
  };
  services.postgresqlBackup = {
    enable = true;
    databases = [ "discord-ai-bot" ];
  };
  sops.secrets = {
    "discord-ai-bot/database-url".restartUnits = [ "discord-ai-bot.service" ];
    "discord-ai-bot/oauth-encryption-key".restartUnits = [ "discord-ai-bot.service" ];
  };
  services.discord-ai-bot = {
    settings.database_backend = "postgres";
    credentialFiles = {
      DATABASE_URL = config.sops.secrets."discord-ai-bot/database-url".path;
      OAUTH_ENCRYPTION_KEY = config.sops.secrets."discord-ai-bot/oauth-encryption-key".path;
    };
  };
}
```

For peer authentication the URL can use `postgresql:///discord-ai-bot?host=/run/postgresql&user=discord-ai-bot`. Include the resulting database dump in the host’s off-site backup job. Restore the dump and supply the matching `OAUTH_ENCRYPTION_KEY` before starting the bot. The dump includes channels, groups, schedules, prompt revisions, usage, and encrypted sign-ins. [PostgreSQL dump and restore](https://www.postgresql.org/docs/current/backup-dump.html)

To move an existing bot, first configure the key and start the SQLite version once to migrate any old OAuth files. Stop the bot and make a SQLite snapshot with `sqlite3 discord-ai.sqlite '.backup bot-snapshot.sqlite'`. With a PostgreSQL connection available and the destination service stopped, use the same key and run `nix run . -- --config postgres.toml --import-sqlite bot-snapshot.sqlite` from the dev shell. The import reads the snapshot and requires a fresh PostgreSQL database. Start the bot on PostgreSQL after the import finishes.

## Configure an MCP lookup

1. Open **MCP connections** and add a name and a Streamable HTTP URL. Choose **Browser OAuth** for protected servers or **None** for public servers.
2. Select **Authorize in browser** and sign in with the provider. Then select **Test connection** and enable the read-only tools the bot should use. The bot checks the allowlist again on every lookup.
3. For servers that require a pre-registered public client, enter its client ID under **OAuth options**. The app uses the provider’s advertised scopes unless you enter a narrower scope set. Select an account or grant with read access to the intended dataset.

The default OAuth callback is `http://127.0.0.1:3030/mcp/oauth/callback`. For remote browser access behind an HTTPS reverse proxy, set `admin_public_url` to the dashboard's public origin. The app publishes a client metadata document at `/mcp/oauth/client.json` for providers that support URL-based client registration. That specific route must be readable by the provider for this registration method. Providers can also use dynamic registration, or accept a pre-registered public client. The callback and controls require dashboard authentication. [MCP authorization specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization)

A deployment can add a tool policy under `mcp` for the exact URL, including `fixed_arguments` and `result_fields`. That policy applies to browser-authorized connections too. Use individual JSON Pointers from `structuredContent` when excluding fields. A deployment may additionally provision a scoped bearer `credential` and add it through **Use an endpoint from the deployment configuration**. Use `require_read_only_hint = false` only with a reviewed deployment policy for older servers that omit annotations. Set `write = true` on an individual tool policy to require a group grant regardless of its advertised annotation.

With read access to Runekist’s `get_clan_development` and no `result_fields` filter, Discord replies and channel previews can render full English Guardsmen and Specialists lists directly from Runekist’s groups. The bot recounts names after exact, case-insensitive exclusions, lists maximum-tier players together and distinguishes conflicting research from missing progress. Individual questions and custom reports still use ordinary lookups.

The bot supports MCP Streamable HTTP revisions 2025-03-26 through 2025-11-25 for tool calls, including JSON and SSE replies. Use HTTPS for remote endpoints. For local testing, the app also accepts HTTP on a loopback MCP endpoint. [MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)

## Adding a second Discord server

1. In the bot dashboard, open **Channels & updates** and expand **Server settings** for the existing server. Select its existing MCP connection and save. This preserves its tool access while you set up the second server.
2. In the [Discord Developer Portal](https://discord.com/developers/applications), open the existing application. Under **Installation**, enable **Guild Install**. Use **OAuth2 → URL Generator**, choose the **bot** scope and **View Channels**, **Send Messages**, and **Read Message History**, then copy the generated URL. If someone outside the application team will install it, enable **Public Bot** under **Bot**. The second server admin opens the link, selects **Add to Server**, chooses their server and authorizes it. They need **Manage Server**. Both servers use the same running bot and token. [Discord installation](https://docs.discord.com/developers/resources/application#installation-context)
3. Under **MCP connections**, add a distinct connection name for the second account (the same MCP URL can be reused), sign in with its intended account, test the connection and grant the required tools. Under **Channels & updates**, add an allowed channel in the new server. Expand its **Server settings**, select its MCP connections and save its additional instructions. **System prompt** controls the shared instructions. Its **Test context** selector runs a draft against a saved channel.
4. To receive user follow-ups when the Discord reply ping is switched **off**, the application owner enables **Bot → Privileged Gateway Intents → Message Content Intent** and saves. Then set top-level `discord_message_content = true` in TOML, or `services.discord-ai-bot.settings.discord_message_content = true;` on NixOS, and restart or redeploy. If the Portal requires approval, leave the deployment setting off until Discord grants it. [Discord Message Content intent](https://docs.discord.com/developers/events/gateway#message-content-intent)
5. In each enabled channel, mention the bot, then use **Reply** on its answer with the mention toggle off. For a send, ask for a draft, check its destination and text, then reply `confirm` to that preview.

After the first server profile is saved, the bot only offers connections assigned to the request’s server. Two saved servers also require explicit assignments if neither has been configured yet. A single-server installation with no saved profile retains its original grants. A connection assignment still requires an appropriate tool grant. Channel reports, schedule runs and previews use their target server. A DM with no server selection uses the shared prompt. For short names, map lowercase aliases to Discord guild IDs in the TOML `[dm_server_aliases]` table (for example, `main = 123456789012345678`). In an authorized DM, send `servers` to list your available shortcuts, then send `main: your question`. The longer `server main your question` and existing `server SERVER_ID your question` forms also work. The bot verifies Discord membership and uses the caller’s DM tool grants. Native replies to that answer retain the selected server.

## Discord groups and tool access

1. In **Discord groups**, create a group, such as `point-editors`. Choose a Discord server and search for members by username or server nickname. The dashboard saves member IDs and looks up their names through Discord. Use **Edit member IDs manually** for users you already know by ID. Enable **Allow members to DM the bot** if the group should be able to start one-to-one conversations. In an enabled channel, mention the bot or reply to a message it sent.
2. In **MCP connections**, test the server and choose **Add access** beside a tool. Read-only tools support grants for everyone, direct messages, saved channels, and groups. Grants are additive. Remove an existing **Everyone** grant to restrict a tool to specific targets. People still need DM permission from a Discord group to start a direct conversation. A tool with a write-capable or missing read-only annotation requires a group grant by default and a provider credential with the corresponding permission.
3. Use `{{discord_groups}}` in the system prompt to insert the requester’s verified group names as a JSON list. For example, “For members of point-editors, use the points tool when explicitly asked to change points.” Rust independently checks membership and the saved grant before calling a group-only tool. Administrators can revoke a grant or update the roster from the dashboard.

**Export access JSON** downloads one connection’s grant policy and reference lists of saved channels, groups, and discoverable tools. The file contains no credentials, member rosters, or messages. To edit or restore the policy, use **Import access JSON** on the matching connection. A version 1 document has `connection` and `grants` fields. Each grant names a `tool` and a `scope` with one of these shapes:

```json
[
  {"type":"everyone"},
  {"type":"direct_messages"},
  {"type":"channel","guild_id":"111","channel_id":"222"},
  {"type":"group","name":"point-editors"},
  {"type":"group_direct_messages","name":"point-editors"}
]
```

Choose a group in DMs to require group membership and a private conversation together. For a DM-only tool, grant only that scope. Import validates the tool catalog and access targets before replacing the connection’s grants as a single transaction. An empty `grants` array clears that connection’s access.

## Channels and scheduled updates

- In **Channels & updates**, choose a Discord server and a text or announcement channel the bot can see. Set **Enable replies** or **Disable replies** on each saved channel. The bot responds to mentions and native replies to its messages. To allow mentions in a thread, choose **Enter channel IDs manually** and enter its server and thread IDs. Channels from the deployment configuration start with replies enabled, and dashboard toggles apply immediately and persist in the database.
- Create an update with a prompt, target channel, and repeat interval. Choose a UTC time for daily, weekday, or weekly posts, or select **Every N hours** and optionally set a **Start time (UTC)**. The first run uses the next occurrence of that time, or waits one interval if left blank. An enabled interval keeps its cadence when you edit the prompt or target. Clear **Run on schedule** and save to pause an update. You can schedule posts in channels with mention replies disabled.
- Choose **Preview** in the new or existing update editor to run the current form with the target channel’s live read-only tools. The generated messages appear only in the dashboard. **Usage** records the preview as a prompt test.
- Create reusable entries in **Reports**. Select one as a schedule's report source, or ask `@Bot report weekly-standings` in an allowed channel. `report` lists available aliases, and a unique prefix works with the `report` command. Reports use only read tools available to the caller or scheduled target. Changes to a saved report apply to schedules that reference it.
- In **Reports**, create a Lua report or add a Lua script to an existing alias. Paste code or generate a draft from a description using the selected preview channel's tool catalog. Preview runs the editor contents against that channel with an optional simulated UTC time. Save and publish to use the script in schedules and Discord. Restore a previously published script or the original prompt from the editor.
- A Lua report returns a Discord Markdown string or `NO_POST` followed by a short reason. Use `mcp(connection, tool, args)` for a scoped read-only call, `ctx.slot` and `ctx.run_at` for Unix seconds, `timestamp(iso)` for RFC 3339 parsing, and `date(seconds, zone, pattern)` for time formatting. Reports run in a fresh Lua state with bounded execution time, memory, instructions and MCP calls. Report execution makes no model calls. Draft generation uses the configured OpenAI model.
- A scheduled result starting with `NO_POST` skips delivery. Preview shows the reason, and the dashboard records the live run as skipped. Scheduled delivery supports Discord text messages.
- An update uses its own prompt, the active system prompt, and read-only MCP tools granted to everyone or its target channel. The bot verifies that the target belongs to the saved server and posts with mentions suppressed. The latest outcome is shown on the schedule, and **Usage** records the active prompt version and API token usage.
- The scheduler can pick up an update within ten minutes of its scheduled time after a restart. Older occurrences are skipped, and the database records each scheduled time once.

## Usage and prompts

The dashboard counts Discord replies and failures and shows daily input and output tokens for 7 or 30 UTC days. It groups usage by the model returned by the API and includes actual reported usage from tool round trips, scheduled updates, failed attempts with reported usage, and dashboard prompt tests. The cost column estimates token charges from the rates in the configuration, including cached input where reported. Models without a rate show unavailable estimates. Estimates exclude other billing adjustments and fees. [GPT-6 Luna pricing](https://developers.openai.com/api/docs/models/gpt-6-luna)

A draft becomes a separate revision when saved. Test it with a sample mention in **System prompt**. Tests use an empty group list. Selecting a saved channel includes its server instructions and the read tools available there. A shared-prompt test has no server assignment. Answers appear in the authenticated dashboard. Publish the saved draft to activate it, or restore a previously published version from the same page. Each attempt references the exact version it used. An in-progress reply keeps the version it started with.

Discord follow-ups use up to three recent exchanges for the same person in the same DM, channel or thread. Native **Reply** follows the exact bot message selected, including any part of a split answer. Each delivered answer is remembered in memory for ten minutes. When a cached exchange is unavailable, the bot can use the visible bot message referenced by Discord for an ordinary follow-up. Access changes and restarts clear the private context. Schedules and dashboard tests start fresh.

Outbound `send_*` tools, supported Runekist preview/post pairs (CP runs and transfers, journal fines and resource payouts), and writes requested as drafts can produce an actionable preview. Its requester can reply `confirm` or `yes, send it` on any part of that preview. The bot submits the saved arguments after checking current access. Separate previews can be confirmed in either order. The proposal and provider receipt stay in memory and expire with the message. An uncertain keyed submission can be retried by replying `retry` to the original preview. It reuses the saved key. Other actions with an uncertain outcome require checking the provider. A stale preview requires a fresh review.

The app persists Discord message IDs for deduplication, attempt status and timings, prompt version IDs, and API usage. By default, mention text and answer text stay in memory. Preview input and MCP results stay in memory. API calls use `store: false`. Preview confirmations use the saved MCP arguments directly. On restart, interrupted attempts are recorded as failures. Those Discord message IDs stay claimed to avoid duplicate replies, including after an ambiguous delivery. [Responses API conversation state](https://developers.openai.com/api/docs/guides/conversation-state)

The `mcp_tool_calls` table records dispatched tool calls across Discord, reports, and previews. Each row links to an existing attempt and records the connection and tool names, request context, elapsed milliseconds, outcome, HTTP status, available protocol or recognized tool error codes, and whether the result was trimmed. The `selectors` column contains JSON with approved categorical values such as `family`, `range`, and `view`. Other tool arguments and tool results stay in memory. An hourly job prunes records at 30 days. Database backups follow the host's backup retention.

Summarize observed calls with this query on either database backend.

```sql
SELECT connection, tool, selectors, status, count(*) AS calls
FROM mcp_tool_calls
GROUP BY connection, tool, selectors, status
ORDER BY calls DESC;
```

### Opt-in research capture

Set `research_capture_channels` to an explicit list of guild and channel pairs to collect examples from direct bot mentions in those channels. Omit the list to keep text capture disabled. The channel must also permit replies. DMs, ambient conversation, scheduled posts, and previews are outside the capture scope.

```toml
[[research_capture_channels]]
guild_id = "123456789012345678"
channel_id = "234567890123456789"
```

The private `research_cases` table stores a redacted question and the delivered reply, including error messages. It joins to `attempts`, `mcp_tool_calls` ordered by ID, and `model_calls`, including for questions with no tool calls. The sanitizer removes configured credentials, common token forms, mentions, email-like strings, Discord IDs, and URLs. Review free text for other personal information before sharing or exporting examples. The same 30-day expiry applies to these records.

## First deployment check

- Start the NixOS unit and confirm **Connected** and the intended guild/channel pair in the dashboard.
- Ask about a known live record in an allowed test channel. Confirm one reply grounded in the scoped source and one new Discord attempt with the active prompt version. The model totals should include both Responses API calls when one tool is used.
- Send a mention outside the channel allowlist and confirm the bot stays silent and no attempt appears. Check the same for an ordinary message, a bot message, and a reply to someone else without an explicit bot mention.
- Save and test a draft, publish it, then restore the previous version. Verify the preview appears only on the dashboard and subsequent Discord attempts reference the restored version.
- Inspect the unit and journal for credential names and runtime file paths only. For a staging secret leak test, use disposable canaries and search the service's build closure and logs without printing matches. Provision real credentials after the check.
