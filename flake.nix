{
  description = "Hardware-safe Intel CPU voltage, power limit, thermal, and telemetry suite for Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      linvolt = pkgs.rustPlatform.buildRustPackage {
        pname = "linvolt";
        version = "0.1.0";

        src = pkgs.lib.cleanSource ./.;

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        nativeBuildInputs = [
          pkgs.pkg-config
          pkgs.wrapGAppsHook4
          pkgs.makeWrapper
        ];

        buildInputs = [
          pkgs.gtk4
          pkgs.libadwaita
          pkgs.cairo
          pkgs.glib
          pkgs.adwaita-icon-theme
          pkgs.hicolor-icon-theme
        ];

        dontWrapGApps = true;

        postInstall = ''
          install -Dm644 data/org.linvolt.Daemon1.conf "$out/share/dbus-1/system.d/org.linvolt.Daemon1.conf"
          install -Dm644 data/org.linvolt.policy "$out/share/polkit-1/actions/org.linvolt.policy"
          install -Dm644 data/org.linvolt.Linvolt.desktop "$out/share/applications/org.linvolt.Linvolt.desktop"
          install -Dm644 data/org.linvolt.Linvolt.svg "$out/share/icons/hicolor/scalable/apps/org.linvolt.Linvolt.svg"
        '';

        preFixup = ''
          wrapProgram "$out/bin/linvolt-gui" \
            "''${gappsWrapperArgs[@]}" \
            --prefix XDG_DATA_DIRS : "${pkgs.adwaita-icon-theme}/share:${pkgs.hicolor-icon-theme}/share"
        '';

        meta = {
          description = "Hardware-safe Intel CPU voltage, power limit, thermal, and telemetry suite for Linux";
          homepage = "https://github.com/Valranir/linvolt";
          license = pkgs.lib.licenses.gpl3Plus;
          platforms = [ system ];
          mainProgram = "linvolt-gui";
        };
      };
    in
    {
      packages.${system} = {
        inherit linvolt;
        default = linvolt;
      };

      apps.${system}.default = {
        type = "app";
        program = "${linvolt}/bin/linvolt-gui";
      };

      nixosModules = {
        linvolt =
          { pkgs, lib, ... }:
          {
            imports = [ ./nix/nixos-module.nix ];
            services.linvolt.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.linvolt;
          };
        default = self.nixosModules.linvolt;
      };
    };
}
