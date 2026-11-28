{ slug, port, self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.${slug};
  prefix = lib.toUpper slug;
  ls = cfg.backup.litestream;
  litestreamConfig = pkgs.writeText "${slug}-litestream.yml" (builtins.toJSON {
    dbs = [{ path = "${cfg.dataDir}/db.sqlite"; replicas = ls.replicas; }];
  });
  env = {
    "${prefix}_PORT" = toString cfg.port;
    "${prefix}_BIND" = cfg.bind;
    "${prefix}_DATA_DIR" = cfg.dataDir;
    "${prefix}_BONJOUR" = lib.boolToString cfg.bonjour;
    "${prefix}_OIDC_GROUPS_CLAIM" = cfg.oidc.groupsClaim;
    "${prefix}_OIDC_TOKEN_TYPE" = cfg.oidc.tokenType;
  }
  // lib.optionalAttrs (cfg.orgName != null) { "${prefix}_ORG_NAME" = cfg.orgName; }
  // lib.optionalAttrs (cfg.orgTimezone != null) { "${prefix}_ORG_TIMEZONE" = cfg.orgTimezone; }
  // lib.optionalAttrs (cfg.listen != null) { "${prefix}_LISTEN" = cfg.listen; }
  // lib.optionalAttrs (cfg.publicUrl != null) { "${prefix}_PUBLIC_URL" = cfg.publicUrl; }
  // lib.optionalAttrs (cfg.oidc.issuer != null) { "${prefix}_OIDC_ISSUER" = cfg.oidc.issuer; }
  // lib.optionalAttrs (cfg.oidc.clientId != null) { "${prefix}_OIDC_CLIENT_ID" = cfg.oidc.clientId; }
  // lib.optionalAttrs (cfg.oidc.audience != null) { "${prefix}_OIDC_AUDIENCE" = cfg.oidc.audience; }
  // lib.optionalAttrs (cfg.oidc.adminGroups != [ ]) {
    "${prefix}_OIDC_ADMIN_GROUPS" = lib.concatStringsSep "," cfg.oidc.adminGroups;
  }
  // lib.optionalAttrs (cfg.libraryRoots != [ ]) {
    "${prefix}_LIBRARY_ROOTS" = lib.concatStringsSep "," cfg.libraryRoots;
  }
  // lib.optionalAttrs (cfg.maxUploadBytes != null) { "${prefix}_MAX_UPLOAD_BYTES" = toString cfg.maxUploadBytes; }
  // lib.optionalAttrs (cfg.minFreeBytes != null) { "${prefix}_MIN_FREE_BYTES" = toString cfg.minFreeBytes; }
  // lib.optionalAttrs (cfg.listenMode != null) { "${prefix}_LISTEN_MODE" = cfg.listenMode; }
  // lib.optionalAttrs cfg.trustForwardedFor { "${prefix}_TRUST_FORWARDED_FOR" = "true"; }
  // lib.optionalAttrs (cfg.bootstrapTokenFile != null) {
    "${prefix}_BOOTSTRAP_TOKEN_FILE" = "%d/bootstrap-token";
  }
  // cfg.environment;
in
{
  imports = [
    (lib.mkRenamedOptionModule [ "services" slug "timezone" ] [ "services" slug "orgTimezone" ])
  ];

  options.services.${slug} = {
    enable = lib.mkEnableOption "the ${slug} server";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.system}.server;
      defaultText = lib.literalExpression "self.packages.\${pkgs.system}.server";
    };
    port = lib.mkOption { type = lib.types.port; default = port; };
    bind = lib.mkOption { type = lib.types.str; default = "0.0.0.0"; };
    dataDir = lib.mkOption { type = lib.types.str; default = "/var/lib/${slug}"; };
    openFirewall = lib.mkOption { type = lib.types.bool; default = false; };
    bonjour = lib.mkOption { type = lib.types.bool; default = true; };
    orgName = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "Grace Church";
      description = "Organization name shown in the apps and on paired TVs. null leaves it to Studio's first-run setup; set, it is locked.";
    };
    orgTimezone = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "America/Chicago";
      description = "IANA zone for every schedule. null uses the host zone (else UTC) and lets Studio change it; set, it is locked.";
    };
    listen = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "unix:/run/${slug}/${slug}.sock";
      description = "unix:/path listens on a unix socket instead of bind:port (Bonjour is not advertised).";
    };
    publicUrl = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "https://screens.example.org";
      description = "Externally reachable base URL when behind a reverse proxy.";
    };
    libraryRoots = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "/srv/signage" ];
      description = "Directories that local media libraries may live under. They are made writable for the service; the service user must be able to write to them.";
    };
    bootstrapTokenFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
    };
    maxUploadBytes = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      example = 10737418240;
      description = "Largest single upload, in bytes (the server's default is 64 GiB). Bodies without a Content-Length are held to it as they stream.";
    };
    minFreeBytes = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.unsigned;
      default = null;
      description = "Free space an upload must leave on the data volume, in bytes (the server's default is 512 MiB).";
    };
    listenMode = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "[0-7]{3,4}");
      default = null;
      example = "660";
      description = "Octal permission bits of the unix socket when `listen` is set (the server's default is 666: every request still needs a token). Use 660 and give the proxy's group access to restrict who can connect.";
    };
    trustForwardedFor = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Believe the last X-Forwarded-For hop as the client address (shown to people approving a sign-in code and used for per-address limits). Only enable behind a reverse proxy you control that sets the header.";
    };
    backup.litestream = {
      enable = lib.mkEnableOption "continuous SQLite replication with Litestream (a separate service sharing the server's user)";
      replicas = lib.mkOption {
        type = lib.types.listOf (lib.types.attrsOf lib.types.anything);
        default = [ ];
        example = lib.literalExpression ''[ { url = "s3://my-bucket/simplescreen"; } ]'';
        description = ''
          Litestream replica definitions (see https://litestream.io/reference/config/). Do not put credentials here:
          the config lands in the world-readable Nix store. Give them to the service with `environmentFile`.
          Local library directories and media blobs are not in the database and are not covered: back those up separately.
        '';
      };
      environmentFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "File of KEY=value lines (for example LITESTREAM_ACCESS_KEY_ID and LITESTREAM_SECRET_ACCESS_KEY), read by systemd.";
      };
    };
    oidc = {
      issuer = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
      clientId = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
      audience = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
      groupsClaim = lib.mkOption { type = lib.types.str; default = "groups"; };
      adminGroups = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
      tokenType = lib.mkOption {
        type = lib.types.enum [ "access_token" "id_token" ];
        default = "access_token";
      };
    };
    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.oidc.issuer == null || cfg.oidc.clientId != null || cfg.oidc.audience != null;
        message = "services.${slug}.oidc.issuer is set without oidc.clientId or oidc.audience: the server refuses to start, because it could not tell tokens meant for it from tokens the issuer signed for other applications.";
      }
      {
        assertion = !ls.enable || ls.replicas != [ ];
        message = "services.${slug}.backup.litestream.enable needs at least one replica.";
      }
      {
        assertion = !ls.enable || cfg.dataDir == "/var/lib/${slug}";
        message = "services.${slug}.backup.litestream shares the server's DynamicUser state directory, which needs the default dataDir.";
      }
    ];

    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = lib.optional (cfg.listen == null) cfg.port;
      allowedUDPPorts = lib.optional cfg.bonjour 5353;
    };

    systemd.services.${slug} = {
      description = "${slug} server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      environment = env;
      serviceConfig = {
        ExecStart = lib.getExe cfg.package;
        DynamicUser = true;
        # With Litestream both units must resolve to one dynamic user, so name it (the default is the unit name).
        User = lib.mkIf ls.enable slug;
        StateDirectory = lib.mkIf (cfg.dataDir == "/var/lib/${slug}") slug;
        RuntimeDirectory = slug;
        ReadWritePaths = lib.optional (cfg.dataDir != "/var/lib/${slug}") cfg.dataDir ++ cfg.libraryRoots;
        LoadCredential = lib.mkIf (cfg.bootstrapTokenFile != null)
          [ "bootstrap-token:${toString cfg.bootstrapTokenFile}" ];
        Restart = "on-failure";
        RestartSec = 2;
        LimitNOFILE = 1048576;
        # Ceilings so a runaway request cannot take the whole host; generous for a screen server.
        TasksMax = 4096;
        MemoryMax = "2G";
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        ProtectControlGroups = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" "AF_NETLINK" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        CapabilityBoundingSet = "";
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" "~@privileged" ];
        # The state directory (database, blobs, tokens) is the service's own: nobody else on the host reads it. No UMask:
        # files written into a shared local media library keep their usual permissions.
        StateDirectoryMode = lib.mkIf (cfg.dataDir == "/var/lib/${slug}") "0700";
      };
    };

    systemd.services."${slug}-litestream" = lib.mkIf ls.enable {
      description = "${slug} database replication (Litestream)";
      wantedBy = [ "multi-user.target" ];
      after = [ "${slug}.service" ];
      bindsTo = [ "${slug}.service" ];
      serviceConfig = {
        ExecStart = "${lib.getExe pkgs.litestream} replicate -config ${litestreamConfig}";
        DynamicUser = true;
        User = slug;
        StateDirectory = slug;
        StateDirectoryMode = "0700";
        EnvironmentFile = lib.mkIf (ls.environmentFile != null) (toString ls.environmentFile);
        Restart = "on-failure";
        RestartSec = 5;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        # ProtectSystem makes the rest of the filesystem read-only: a replica on a local path needs it listed.
        ReadWritePaths = map (r: r.path) (lib.filter (r: (r.type or "") == "file" && r ? path) ls.replicas);
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
        RestrictNamespaces = true;
        LockPersonality = true;
        SystemCallArchitectures = "native";
      };
    };
  };
}
