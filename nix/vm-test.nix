{ pkgs, module }:
pkgs.testers.runNixOSTest {
  name = "discord-ai-bot";
  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    environment.systemPackages = [ pkgs.curl pkgs.sqlite ];
    services.discord-ai-bot = {
      enable = true;
      settings.model = "gpt-6.2-astra";
      nginxHelper = {
        enable = true;
        domain = "bot.test";
        enableACME = false;
      };
      credentialFiles = {
        ADMIN_PASSWORD = "/run/bot-fixture/ADMIN_PASSWORD";
        OPENAI_API_KEY = "/run/bot-fixture/OPENAI_API_KEY";
        DISCORD_BOT_TOKEN = "/run/bot-fixture/DISCORD_BOT_TOKEN";
      };
    };
    services.nginx.appendHttpConfig = "access_log /var/log/nginx/integration-access.log;";
    systemd.services.discord-ai-bot = {
      wantedBy = pkgs.lib.mkForce [];
      environment.DISCORD_AI_LOAD_DOTENV = "1";
    };
  };

  testScript = ''
    import subprocess
    from pathlib import Path
    from tempfile import TemporaryDirectory

    machine.wait_for_unit("multi-user.target")
    machine.succeed("install -m 0700 -d /run/bot-fixture")
    machine.succeed("umask 077; for name in ADMIN_PASSWORD OPENAI_API_KEY DISCORD_BOT_TOKEN; do cat /proc/sys/kernel/random/uuid > /run/bot-fixture/$name; done")
    machine.succeed("""umask 077; printf 'machine 127.0.0.1 login admin password %s\n' "$(cat /run/bot-fixture/ADMIN_PASSWORD)" > /run/bot-fixture/netrc""")
    machine.succeed("systemctl start discord-ai-bot")
    machine.wait_for_open_port(3030)
    machine.wait_for_unit("nginx.service")
    machine.wait_for_open_port(80)
    machine.succeed("""test "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3030/)" = 401""")
    machine.succeed("""test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: bot.test' http://127.0.0.1/groups)" = 401""")
    machine.succeed("curl -fsS --netrc-file /run/bot-fixture/netrc -H 'Host: bot.test' http://127.0.0.1/ > /run/bot-fixture/page")
    machine.succeed("grep -q 'Daily token usage' /run/bot-fixture/page")
    machine.succeed("curl -fsS --netrc-file /run/bot-fixture/netrc -H 'Host: bot.test' http://127.0.0.1/groups | grep -q 'Create group'")
    machine.succeed("curl -fsS --netrc-file /run/bot-fixture/netrc -H 'Host: bot.test' http://127.0.0.1/channels | grep -q 'Scheduled updates'")
    machine.succeed("""test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: bot.test' --netrc-file /run/bot-fixture/netrc 'http://127.0.0.1/mcp/oauth/callback?code=mock-code-logging-canary')" = 303""")
    machine.succeed("grep -q 'GET /groups' /var/log/nginx/integration-access.log")
    machine.fail("grep -q 'mock-code-logging-canary' /var/log/nginx/integration-access.log")
    db = "/var/lib/discord-ai-bot/discord-ai.sqlite"
    machine.succeed(f"""test "$(sqlite3 {db} 'SELECT active FROM prompt_state')" = 1""")
    machine.succeed(f"""sqlite3 {db} "INSERT INTO attempts (message_id,kind,prompt_version,status) VALUES ('123','Discord',1,'completed')" """)
    machine.succeed("printf 'malformed dotenv fixture\n' > /var/lib/discord-ai-bot/.env")
    machine.succeed("systemctl restart discord-ai-bot")
    machine.wait_for_open_port(3030)
    machine.succeed(f"""test "$(sqlite3 {db} 'SELECT count(*) FROM attempts WHERE message_id=123')" = 1""")
    machine.succeed("journalctl -u discord-ai-bot --no-pager > /run/bot-fixture/journal")
    machine.succeed("systemctl cat discord-ai-bot > /run/bot-fixture/unit")
    machine.succeed("cat /run/bot-fixture/ADMIN_PASSWORD /run/bot-fixture/OPENAI_API_KEY /run/bot-fixture/DISCORD_BOT_TOKEN > /run/bot-fixture/canaries")
    machine.succeed("""nix-store --query --requisites "$(readlink -f /run/current-system)" > /run/bot-fixture/closure""")
    machine.succeed("grep -q -- '-discord-ai-bot-0.1.0$' /run/bot-fixture/closure")
    machine.succeed("rc=0; grep -qFa -f /run/bot-fixture/canaries /run/bot-fixture/page /run/bot-fixture/journal /run/bot-fixture/unit || rc=$?; test $rc = 1")
    # Run the closure scan on the build host so the VM does not traverse it under emulation.
    with TemporaryDirectory(dir=machine.shared_dir) as directory:
        shared = Path(directory)
        machine.succeed(f"cp /run/bot-fixture/canaries /run/bot-fixture/closure /tmp/shared/{shared.name}/")
        paths = (shared / "closure").read_text().splitlines()
        scan = subprocess.run(
            ["${pkgs.gnugrep}/bin/grep", "-rlaFf", str(shared / "canaries"), *paths],
            stdout=subprocess.DEVNULL,
            check=False,
        )
        assert scan.returncode == 1, "NixOS closure scan found a credential canary or failed"
  '';
}
