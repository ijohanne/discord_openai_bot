{ pkgs, module }:
pkgs.testers.runNixOSTest {
  name = "discord-ai-bot-postgres";
  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    environment.systemPackages = [ pkgs.curl pkgs.postgresql_18 pkgs.util-linux ];
    services.postgresql = {
      enable = true;
      package = pkgs.postgresql_18;
      ensureDatabases = [ "discord-ai-bot" "bot-restore-test" ];
      ensureUsers = [ { name = "discord-ai-bot"; ensureDBOwnership = true; } ];
    };
    services.postgresqlBackup = {
      enable = true;
      databases = [ "discord-ai-bot" ];
      compression = "none";
      pgdumpOptions = "--no-owner";
    };
    services.discord-ai-bot = {
      enable = true;
      settings.database_backend = "postgres";
      credentialFiles = {
        ADMIN_PASSWORD = "/run/bot-fixture/ADMIN_PASSWORD";
        OPENAI_API_KEY = "/run/bot-fixture/OPENAI_API_KEY";
        DISCORD_BOT_TOKEN = "/run/bot-fixture/DISCORD_BOT_TOKEN";
        DATABASE_URL = "/run/bot-fixture/DATABASE_URL";
        OAUTH_ENCRYPTION_KEY = "/run/bot-fixture/OAUTH_ENCRYPTION_KEY";
      };
    };
    systemd.services.discord-ai-bot.wantedBy = pkgs.lib.mkForce [];
  };

  testScript = ''
    machine.wait_for_unit("postgresql.service")
    machine.succeed("install -m 0700 -d /run/bot-fixture")
    machine.succeed("umask 077; for name in ADMIN_PASSWORD OPENAI_API_KEY DISCORD_BOT_TOKEN; do cat /proc/sys/kernel/random/uuid > /run/bot-fixture/$name; done")
    machine.succeed("umask 077; head -c 32 /dev/urandom | base64 > /run/bot-fixture/OAUTH_ENCRYPTION_KEY")
    machine.succeed("umask 077; printf '%s\\n' 'postgresql:///discord-ai-bot?host=/run/postgresql&user=discord-ai-bot&sslmode=disable' > /run/bot-fixture/DATABASE_URL")
    machine.succeed("systemctl start discord-ai-bot")
    machine.wait_for_open_port(3030)
    machine.succeed("""test "$(systemctl show -p NRestarts --value discord-ai-bot)" = 0""")
    machine.succeed("""test "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3030/)" = 401""")
    machine.succeed("""test "$(runuser -u postgres -- psql -At -d discord-ai-bot -c 'SELECT active FROM prompt_state')" = 1""")
    machine.succeed("""runuser -u postgres -- psql -v ON_ERROR_STOP=1 -d discord-ai-bot -c "
      INSERT INTO connections(name,endpoint) VALUES ('fixture','https://example.invalid');
      INSERT INTO dashboard_connections(connection,id,oauth,scopes) VALUES ('fixture','oauth-fixture',1,'fixture:read');
      INSERT INTO oauth_credentials(connection_id,ciphertext) VALUES ('oauth-fixture',decode('013fed','hex'));
      INSERT INTO attempts(message_id,kind,prompt_version,status) VALUES ('123','Discord',1,'completed');
    " """)
    machine.succeed("systemctl start postgresqlBackup-discord-ai-bot.service")
    machine.succeed("runuser -u postgres -- psql -v ON_ERROR_STOP=1 -d bot-restore-test -f /var/backup/postgresql/discord-ai-bot.sql")
    machine.succeed("""test "$(runuser -u postgres -- psql -At -d bot-restore-test -c "SELECT encode(ciphertext,'hex') FROM oauth_credentials")" = 013fed""")
    machine.succeed("""test "$(runuser -u postgres -- psql -At -d bot-restore-test -c "SELECT count(*) FROM attempts WHERE message_id='123'")" = 1""")
  '';
}
