{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.linvolt;
  tomlFormat = pkgs.formats.toml { };

  defaultProfiles = {
    Default = {
      fivr = {
        Core = 0.0;
        Gpu = 0.0;
        Cache = 0.0;
        Uncore = 0.0;
        AnalogIo = 0.0;
      };
    };

    Balanced = {
      fivr = {
        Core = 0.0;
        Gpu = 0.0;
        Cache = 0.0;
        Uncore = 0.0;
        AnalogIo = 0.0;
      };
      thermal = {
        bd_prochot_enabled = true;
        prochot_offset_c = 0;
        turbo_disabled = false;
      };
      hwp = {
        epp = "balance_performance";
      };
    };

    Performance = {
      fivr = {
        Core = -50.0;
        Gpu = 0.0;
        Cache = -40.0;
        Uncore = 0.0;
        AnalogIo = 0.0;
      };
      tpl = {
        pl1 = {
          watts = 75.0;
          tau_secs = 28.0;
          enabled = true;
          clamped = true;
        };
        pl2 = {
          watts = 157.0;
          tau_secs = 0.00244;
          enabled = true;
          clamped = false;
        };
        sync_mmio = true;
        allow_lock = false;
      };
      thermal = {
        bd_prochot_enabled = true;
        prochot_offset_c = 0;
        turbo_disabled = false;
      };
      hwp = {
        epp = "performance";
      };
    };

    Battery = {
      fivr = {
        Core = 0.0;
        Gpu = 0.0;
        Cache = 0.0;
        Uncore = 0.0;
        AnalogIo = 0.0;
      };
      tpl = {
        pl1 = {
          watts = 25.0;
          tau_secs = 28.0;
          enabled = true;
          clamped = true;
        };
        pl2 = {
          watts = 45.0;
          tau_secs = 0.00244;
          enabled = true;
          clamped = true;
        };
        sync_mmio = true;
        allow_lock = false;
      };
      thermal = {
        bd_prochot_enabled = true;
        prochot_offset_c = 0;
        turbo_disabled = false;
      };
      hwp = {
        epp = "balance_power";
      };
    };
  };

  generatedConfigFile = tomlFormat.generate "linvolt-config.toml" {
    schema_version = 1;
    enforce_interval_secs = cfg.enforceIntervalSecs;
    confirm_timeout_secs = cfg.confirmTimeoutSecs;
    ac_profile = cfg.acProfile;
    battery_profile = cfg.batteryProfile;
    profiles = lib.recursiveUpdate defaultProfiles cfg.profiles;
  };
in
{
  options.services.linvolt = {
    enable = lib.mkEnableOption "linvolt hardware-safe Intel CPU tuning daemon and GUI";

    package = lib.mkPackageOption pkgs "linvolt" { };

    loadMsrModule = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to load the Linux `msr` kernel module at boot.";
    };

    enforceIntervalSecs = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 5;
      description = "Periodic power-limit reconciliation interval in seconds (0 disables).";
    };

    confirmTimeoutSecs = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 15;
      description = "Seconds before an unconfirmed transient apply automatically reverts (0 disables).";
    };

    acProfile = lib.mkOption {
      type = lib.types.str;
      default = "Balanced";
      description = "Profile name applied automatically when AC power is connected.";
    };

    batteryProfile = lib.mkOption {
      type = lib.types.str;
      default = "Battery";
      description = "Profile name applied automatically when running on battery.";
    };

    mutableConfig = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        When false (default), `linvoltd` uses a declarative read-only TOML config
        generated from these NixOS options. Set to true to let `linvoltd` manage
        `/etc/linvolt/config.toml` mutably for GUI/CLI profile saving.
      '';
    };

    profiles = lib.mkOption {
      type = lib.types.attrsOf (lib.types.attrsOf lib.types.anything);
      default = { };
      description = ''
        Additional or overridden `linvolt` profile definitions merged into the
        generated declarative configuration when `mutableConfig` is false.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    boot.kernelModules = lib.mkIf cfg.loadMsrModule [ "msr" ];

    environment.systemPackages = [ cfg.package ];

    services.dbus.packages = [ cfg.package ];

    services.upower.enable = lib.mkDefault true;

    security.polkit.enable = true;

    systemd.services.linvoltd = {
      description = "linvolt Hardware-Safe Intel CPU Tuning Daemon";
      wantedBy = [ "multi-user.target" ];
      after = [
        "dbus.service"
        "upower.service"
        "systemd-logind.service"
      ];
      wants = [ "dbus.service" ];

      serviceConfig = {
        Type = "dbus";
        BusName = "org.linvolt.Daemon1";
        ExecStart =
          if cfg.mutableConfig then
            "${cfg.package}/bin/linvoltd"
          else
            "${cfg.package}/bin/linvoltd --config ${generatedConfigFile}";
        Restart = "on-failure";
        RestartSec = 3;

        RuntimeDirectory = "linvolt";
        StateDirectory = "linvolt";
        ConfigurationDirectory = "linvolt";

        CapabilityBoundingSet = [
          "CAP_SYS_RAWIO"
          "CAP_DAC_OVERRIDE"
        ];
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ReadWritePaths = [
          "/etc/linvolt"
          "/var/lib/linvolt"
          "/run/linvolt"
          "-/sys/class/powercap"
          "-/sys/devices/system/cpu"
          "-/dev/cpu"
        ];
      };
    };
  };
}
