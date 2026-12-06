{ config, lib, pkgs, ... }:
let
  cfg = config.services.discord-ai-bot;
  runtimePath = path:
    lib.hasPrefix "/" path && !(lib.hasPrefix builtins.storeDir path)
    && builtins.match ".*[[:space:]:].*" path == null;
  credentialNames = builtins.attrNames cfg.credentialFiles;
  usePostgres = (cfg.settings.database_backend or "sqlite") == "postgres";
  localPostgres = usePostgres && config.services.postgresql.enable;
  proxy = cfg.nginxHelper;
  domain = if proxy.domain == null then "localhost" else proxy.domain;
  adminBind = cfg.settings.admin_bind or "127.0.0.1:3030";
  loopbackBind = builtins.isString adminBind && (
    builtins.match "127[.]0[.]0[.]1:[0-9]+" adminBind != null
    || (lib.hasPrefix "[::1]:" adminBind
      && builtins.match "[0-9]+" (lib.removePrefix "[::1]:" adminBind) != null)
  );
  proxyTls = proxy.enableACME || proxy.useACMEHost != null;
  publicUrl = "https://${domain}/";
  proxyLocation = bodySize: {
    proxyPass = "http://${adminBind}";
    recommendedProxySettings = true;
    extraConfig = ''
      client_max_body_size ${bodySize};
      proxy_read_timeout 200s;
    '';
  };
  defaultProxyLocation = proxyLocation "48k";
in {
  options.services.discord-ai-bot = {
    enable = lib.mkEnableOption "the Discord AI mention bot";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The Discord AI bot package.";
    };
    settings = lib.mkOption {
      type = (pkgs.formats.toml {}).type;
      default = {};
      description = "Non-secret settings written to a TOML file in the Nix store.";
    };
    nginxHelper = {
      enable = lib.mkEnableOption "an nginx virtual host for the Discord AI bot dashboard";
      domain = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "DNS name for the dashboard's nginx virtual host.";
      };
      enableACME = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Provision a TLS certificate with ACME and redirect HTTP to HTTPS.";
      };
      acmeServer = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional ACME directory URL for the dashboard certificate.";
      };
      useACMEHost = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Use an existing NixOS ACME certificate. Set enableACME to false when using this.";
      };
      openFirewall = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Open port 80, plus port 443 when the virtual host uses TLS.";
      };
    };
    credentialFiles = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = {};
      description = "Secret name to decrypted runtime file path, such as a sops.secrets entry's path.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.all (name: builtins.hasAttr name cfg.credentialFiles)
          [ "OPENAI_API_KEY" "DISCORD_BOT_TOKEN" "ADMIN_PASSWORD" ];
        message = "discord-ai-bot requires OPENAI_API_KEY, DISCORD_BOT_TOKEN, and ADMIN_PASSWORD credential files.";
      }
      {
        assertion = lib.all (path: runtimePath path && !(lib.hasContext path))
          (builtins.attrValues cfg.credentialFiles);
        message = "discord-ai-bot credential files must be absolute runtime paths outside the Nix store, with no whitespace or colons.";
      }
      {
        assertion = !usePostgres || builtins.hasAttr "DATABASE_URL" cfg.credentialFiles;
        message = "discord-ai-bot requires a DATABASE_URL credential file when configured for PostgreSQL.";
      }
      {
        assertion = lib.all (name: builtins.match "(OPENAI_API_KEY|DISCORD_BOT_TOKEN|ADMIN_PASSWORD|DATABASE_URL|OAUTH_ENCRYPTION_KEY|MCP_[A-Z0-9_]+)" name != null)
          credentialNames;
        message = "discord-ai-bot received an unsupported credential name.";
      }
    ] ++ lib.optionals proxy.enable [
      {
        assertion = proxy.domain != null && builtins.match "[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?" domain != null;
        message = "discord-ai-bot nginxHelper.domain must be a DNS name.";
      }
      {
        assertion = loopbackBind;
        message = "discord-ai-bot requires a loopback admin_bind when nginxHelper is enabled.";
      }
      {
        assertion = !(proxy.enableACME && proxy.useACMEHost != null);
        message = "discord-ai-bot nginxHelper.enableACME and useACMEHost are mutually exclusive.";
      }
      {
        assertion = proxy.acmeServer == null || proxy.enableACME;
        message = "discord-ai-bot nginxHelper.acmeServer requires enableACME.";
      }
      {
        assertion = !proxyTls || lib.removeSuffix "/" (cfg.settings.admin_public_url or publicUrl) == "https://${domain}";
        message = "discord-ai-bot admin_public_url must match the nginx HTTPS origin.";
      }
    ];

    services.discord-ai-bot.settings.admin_public_url = lib.mkIf (proxy.enable && proxyTls) (lib.mkDefault publicUrl);
    networking.firewall.allowedTCPPorts = lib.mkIf (proxy.enable && proxy.openFirewall)
      ([ 80 ] ++ lib.optional proxyTls 443);
    security.acme.certs = lib.mkIf (proxy.enable && proxy.enableACME && proxy.acmeServer != null) {
      ${domain}.server = proxy.acmeServer;
    };
    services.nginx = lib.mkIf proxy.enable {
      enable = true;
      virtualHosts.${domain} = {
        inherit (proxy) enableACME;
        forceSSL = proxyTls;
        locations."/" = defaultProxyLocation;
        locations."= /mcp/policy" = proxyLocation "4m";
        locations."= /reports/script" = proxyLocation "108k";
        locations."= /reports/script/preview" = proxyLocation "108k";
        locations."= /reports/script/generate" = proxyLocation "120k";
        locations."= /mcp/oauth/callback" = defaultProxyLocation // {
          extraConfig = defaultProxyLocation.extraConfig + ''
            # The callback query contains a short-lived authorization code.
            access_log off;
            error_log /dev/null;
          '';
        };
      } // lib.optionalAttrs (proxy.useACMEHost != null) {
        inherit (proxy) useACMEHost;
      };
    };

    systemd.services.discord-ai-bot = {
      description = "Discord AI mention bot";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ] ++ lib.optional localPostgres "postgresql.target";
      after = [ "network-online.target" "sops-install-secrets.service" ] ++ lib.optional localPostgres "postgresql.target";
      environment.DISCORD_AI_MODE = "production";
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} --config ${(pkgs.formats.toml {}).generate "discord-ai-bot.toml" cfg.settings}";
        LoadCredential = lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentialFiles;
        DynamicUser = true;
        StateDirectory = "discord-ai-bot";
        StateDirectoryMode = "0700";
        WorkingDirectory = "/var/lib/discord-ai-bot";
        UMask = "0077";
        Restart = "on-failure";
        RestartSec = 10;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        NoNewPrivileges = true;
        RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" ];
        LimitCORE = 0;
      };
    };
  };
}
