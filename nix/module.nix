{ slug, port, self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.${slug};
  prefix = lib.toUpper slug;
  ls = cfg.backup.litestream;
  litestreamConfig = pkgs.writeText "${slug}-litestream.yml" (builtins.toJSON {
    dbs = [{ path = "${cfg.dataDir}/db.sqlite"; replicas = ls.replicas; }];
  });
  local = cfg.localStorage;
  storageName = "${slug}-storage";
  # Bundled store secret. Use supplied key, or generate one on first start.
  generatedSecret = "/var/lib/${storageName}-secret/secret";
  localSecret = if local.secretAccessKeyFile != null then toString local.secretAccessKeyFile else generatedSecret;
  # Server storage. Use bundled store when enabled, otherwise `storage`.
  s3 = if local.enable then {
    endpoint = local.publicUrl;
    region = "us-east-1";
    bucket = slug;
    prefix = "";
    pathStyle = true;
    accessKeyId = slug;
    secretAccessKeyFile = localSecret;
    environmentFile = null;
  } else cfg.storage;
  hasStorage = s3.bucket != null;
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
  // lib.optionalAttrs (cfg.oidc.editorGroups != [ ]) {
    "${prefix}_OIDC_EDITOR_GROUPS" = lib.concatStringsSep "," cfg.oidc.editorGroups;
  }
  // lib.optionalAttrs hasStorage ({
    "${prefix}_S3_BUCKET" = s3.bucket;
    "${prefix}_S3_REGION" = s3.region;
    "${prefix}_S3_PATH_STYLE" = lib.boolToString s3.pathStyle;
    "${prefix}_S3_SECRET_ACCESS_KEY_FILE" = "%d/s3-secret";
  }
  // lib.optionalAttrs (s3.endpoint != null) { "${prefix}_S3_ENDPOINT" = s3.endpoint; }
  // lib.optionalAttrs (s3.accessKeyId != null) { "${prefix}_S3_ACCESS_KEY_ID" = s3.accessKeyId; }
  // lib.optionalAttrs (s3.prefix != "") { "${prefix}_S3_PREFIX" = s3.prefix; })
  // lib.optionalAttrs (cfg.listenMode != null) { "${prefix}_LISTEN_MODE" = cfg.listenMode; }
  // lib.optionalAttrs cfg.trustForwardedFor { "${prefix}_TRUST_FORWARDED_FOR" = "true"; }
  // lib.optionalAttrs (cfg.unknownGroups != "trust") { "${prefix}_UNKNOWN_GROUPS" = cfg.unknownGroups; }
  // lib.optionalAttrs cfg.reconcileBucket { "${prefix}_RECONCILE_BUCKET" = "true"; }
  // lib.optionalAttrs (cfg.metrics.listen != null) { "${prefix}_METRICS_LISTEN" = cfg.metrics.listen; }
  // lib.optionalAttrs cfg.telemetry { "${prefix}_TELEMETRY" = "true"; }
  // lib.optionalAttrs (cfg.bootstrapTokenFile != null) {
    "${prefix}_BOOTSTRAP_TOKEN_FILE" = "%d/bootstrap-token";
  }
  // cfg.environment;
in
{
  imports = [
    (lib.mkRenamedOptionModule [ "services" slug "timezone" ] [ "services" slug "orgTimezone" ])
    (lib.mkRemovedOptionModule [ "services" slug "libraryRoots" ] "Files are kept in S3 storage only: set services.${slug}.storage or localStorage.")
    (lib.mkRemovedOptionModule [ "services" slug "maxUploadBytes" ] "Uploads go straight to storage.")
    (lib.mkRemovedOptionModule [ "services" slug "minFreeBytes" ] "Uploads go straight to storage.")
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
      example = "Example Org";
      description = "Organization name shown in the apps and on paired TVs. null leaves it to Studio's first-run setup; set, Studio cannot change it.";
    };
    orgTimezone = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "America/Chicago";
      description = "IANA zone for every schedule. null uses the host zone (else UTC) and lets Studio change it; set, Studio cannot change it.";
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
      description = "Externally reachable base URL when behind a reverse proxy. Setting it turns on the pairing claim link: new TVs show a QR code for `<publicUrl>/claim?code=...`. Without it a TV shows only the code.";
    };
    bootstrapTokenFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
    };
    listenMode = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "[0-7]{3,4}");
      default = null;
      example = "660";
      description = "Octal permission bits of the unix socket when `listen` is set (the server's default is 666: every request still needs a token). Use 660 and give the proxy's group access to restrict who can connect.";
    };
    unknownGroups = lib.mkOption {
      type = lib.types.enum [ "trust" "empty" ];
      default = "trust";
      description = "Roles of a person whose sign-in groups the server has never seen. trust: their keys and invitations keep the rights they were made with. empty: no org role, no monitor role, space roles only from their own membership rows.";
    };
    reconcileBucket = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Run the daily job that moves storage objects nothing in the database owns to .stillframe/trash/ (guarded by an ownership marker and size limits; see the README).";
    };
    trustForwardedFor = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Believe the last X-Forwarded-For hop as the client address (shown to people approving a sign-in code and used for per-address limits). Only enable behind a reverse proxy you control that sets the header.";
    };
    metrics = {
      listen = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "100.64.0.1:9431";
        description = "Address of a listener serving only /metrics, without sign-in: loopback, private or tailnet.";
      };
      openOnInterface = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "tailscale0";
        description = "Open the metrics port in the firewall on this interface only.";
      };
    };
    telemetry = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Send a daily anonymous report: a random install id, versions, bucketed counts, features in use and where errors happened. See the README.";
    };
    storage = {
      endpoint = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "https://s3.example.com";
        description = "S3 endpoint of your own storage (AWS, Garage, Versity and so on). The server and every device must reach it, because files go directly to it. Leave unset when using localStorage.";
      };
      region = lib.mkOption { type = lib.types.str; default = "auto"; };
      bucket = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
      prefix = lib.mkOption { type = lib.types.str; default = ""; description = "Key prefix inside the bucket."; };
      pathStyle = lib.mkOption { type = lib.types.bool; default = true; };
      accessKeyId = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
      secretAccessKeyFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "File holding the secret access key. It is passed to the service as a systemd credential, not through the Nix store.";
      };
      environmentFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "File of KEY=value lines read by systemd, for settings that shouldn't be in the Nix store or a public config, such as ${prefix}_S3_ENDPOINT and ${prefix}_S3_ACCESS_KEY_ID.";
      };
    };
    localStorage = {
      enable = lib.mkEnableOption ''
        a bundled S3 server (Versity S3 Gateway) for ${slug}. It runs as its own service, user, data directory and port;
        other storage services on this host are left alone'';
      package = lib.mkPackageOption pkgs "versitygw" { };
      publicUrl = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "https://media.example.org";
        description = "Address at which the server and every device (including TVs) reach this storage: a reverse proxy in front of it, or http://<host>.local:<port> on a LAN.";
      };
      address = lib.mkOption { type = lib.types.str; default = "127.0.0.1"; };
      port = lib.mkOption { type = lib.types.port; default = 7470; };
      openFirewall = lib.mkOption { type = lib.types.bool; default = false; };
      dataDir = lib.mkOption {
        type = lib.types.str;
        default = "/var/lib/${storageName}";
        description = "Where files are kept, as ordinary files. A directory other than the default must already exist and be writable by the ${storageName} user; its ownership is never changed.";
      };
      secretAccessKeyFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "Secret key for the bundled storage. Unset, one is generated on first start.";
      };
    };
    backup.litestream = {
      enable = lib.mkEnableOption "continuous SQLite replication with Litestream (a separate service sharing the server's user)";
      replicas = lib.mkOption {
        type = lib.types.listOf (lib.types.attrsOf lib.types.anything);
        default = [ ];
        example = lib.literalExpression ''[ { url = "s3://my-bucket/stillframe"; } ]'';
        description = ''
          Litestream replica definitions (see https://litestream.io/reference/config/). Do not put credentials here:
          the config lands in the world-readable Nix store. Give them to the service with `environmentFile`.
          Media files live in S3 storage and are not covered: back that up separately.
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
      editorGroups = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Sign-in groups whose members add and edit content and schedules in every space, without managing people or settings.";
      };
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
        assertion = !local.enable || local.publicUrl != null;
        message = "services.${slug}.localStorage.enable needs localStorage.publicUrl: devices fetch files directly from storage.";
      }
      {
        assertion = !local.enable || (cfg.storage.endpoint == null && cfg.storage.bucket == null);
        message = "services.${slug}: set either localStorage or storage, not both.";
      }
      {
        assertion = !local.enable || cfg.listen != null || local.port != cfg.port;
        message = "services.${slug}.localStorage.port must differ from services.${slug}.port.";
      }
      {
        assertion = local.enable || cfg.storage.bucket == null || ((cfg.storage.accessKeyId != null || cfg.storage.environmentFile != null) && cfg.storage.secretAccessKeyFile != null);
        message = "services.${slug}.storage needs secretAccessKeyFile, and accessKeyId (or an environmentFile that sets it), with bucket.";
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

    networking.firewall = {
      interfaces = lib.optionalAttrs (cfg.metrics.listen != null && cfg.metrics.openOnInterface != null) {
        ${cfg.metrics.openOnInterface}.allowedTCPPorts =
          [ (lib.toInt (lib.last (lib.splitString ":" cfg.metrics.listen))) ];
      };
      allowedTCPPorts = lib.optional (cfg.openFirewall && cfg.listen == null) cfg.port
        ++ lib.optional (local.enable && local.openFirewall) local.port;
      allowedUDPPorts = lib.optional (cfg.openFirewall && cfg.bonjour) 5353;
    };

    systemd.services.${slug} = {
      description = "${slug} server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ] ++ lib.optional local.enable "${storageName}.service";
      wants = [ "network-online.target" ] ++ lib.optional local.enable "${storageName}.service";
      requires = lib.optional (local.enable && local.secretAccessKeyFile == null) "${storageName}-secret.service";
      environment = env;
      serviceConfig = {
        ExecStart = lib.getExe cfg.package;
        DynamicUser = true;
        # With Litestream, name one dynamic user shared by both units.
        User = lib.mkIf ls.enable slug;
        StateDirectory = lib.mkIf (cfg.dataDir == "/var/lib/${slug}") slug;
        RuntimeDirectory = slug;
        ReadWritePaths = lib.optional (cfg.dataDir != "/var/lib/${slug}") cfg.dataDir;
        LoadCredential =
          lib.optional (cfg.bootstrapTokenFile != null) "bootstrap-token:${toString cfg.bootstrapTokenFile}"
          ++ lib.optional hasStorage "s3-secret:${toString s3.secretAccessKeyFile}";
        EnvironmentFile = lib.mkIf (hasStorage && s3.environmentFile != null) (toString s3.environmentFile);
        Restart = "on-failure";
        RestartSec = 2;
        LimitNOFILE = 1048576;
        # Resource ceilings keep a runaway request from taking the host.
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
        # Service-owned state directory. No one else on the host reads database or tokens.
        StateDirectoryMode = lib.mkIf (cfg.dataDir == "/var/lib/${slug}") "0700";
      };
    };

    users = lib.mkIf local.enable {
      users.${storageName} = { isSystemUser = true; group = storageName; };
      groups.${storageName} = { };
    };

    systemd.services."${storageName}-secret" = lib.mkIf (local.enable && local.secretAccessKeyFile == null) {
      description = "${slug} storage secret";
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        StateDirectory = "${storageName}-secret";
        StateDirectoryMode = "0700";
        UMask = "0077";
      };
      script = ''
        if [ ! -s ${generatedSecret} ]; then
          head -c 32 /dev/urandom | base64 | tr -d '/+=\n' > ${generatedSecret}.new
          mv ${generatedSecret}.new ${generatedSecret}
        fi
      '';
    };

    systemd.services.${storageName} = lib.mkIf local.enable {
      description = "${slug} file storage (Versity S3 Gateway)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ] ++ lib.optional (local.secretAccessKeyFile == null) "${storageName}-secret.service";
      wants = [ "network-online.target" ];
      requires = lib.optional (local.secretAccessKeyFile == null) "${storageName}-secret.service";
      script = ''
        if [ ! -w ${lib.escapeShellArg local.dataDir} ]; then
          echo "${local.dataDir} must exist and be writable by the ${storageName} user" >&2
          exit 1
        fi
        # A bucket is a directory.
        mkdir -p ${lib.escapeShellArg "${local.dataDir}/${slug}"}
        export ROOT_ACCESS_KEY_ID=${slug}
        export ROOT_SECRET_ACCESS_KEY="$(cat "$CREDENTIALS_DIRECTORY/s3-secret")"
        exec ${lib.getExe local.package} --port ${local.address}:${toString local.port} --region us-east-1 \
          posix ${lib.escapeShellArg local.dataDir}
      '';
      serviceConfig = {
        User = storageName;
        Group = storageName;
        StateDirectory = lib.mkIf (local.dataDir == "/var/lib/${storageName}") storageName;
        StateDirectoryMode = lib.mkIf (local.dataDir == "/var/lib/${storageName}") "0700";
        ReadWritePaths = lib.optional (local.dataDir != "/var/lib/${storageName}") local.dataDir;
        LoadCredential = [ "s3-secret:${localSecret}" ];
        Restart = "on-failure";
        RestartSec = 2;
        LimitNOFILE = 1048576;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" "AF_NETLINK" ];
        RestrictNamespaces = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        CapabilityBoundingSet = "";
        SystemCallArchitectures = "native";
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
        # `ProtectSystem`. Local-path replicas need `ReadWritePaths`.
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
