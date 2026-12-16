{
  pkgs,
  ...
}:

{
  packages = [
    pkgs.git
    pkgs.gnumake
    pkgs.pkg-config
    pkgs.gtk4
    pkgs.libadwaita
    pkgs.adwaita-icon-theme
    pkgs.hicolor-icon-theme
    pkgs.cairo
    pkgs.glib
    pkgs.dbus
    pkgs.python3
    pkgs.cargo-audit
    pkgs.gitleaks
  ];

  languages.rust = {
    enable = true;
    components = [
      "rustc"
      "cargo"
      "clippy"
      "rustfmt"
      "rust-analyzer"
    ];
  };

  git-hooks.hooks = {
    rustfmt.enable = true;
    clippy = {
      enable = true;
      settings.denyWarnings = true;
    };
    ripsecrets.enable = true;
    commitizen.enable = true;
    check-merge-conflicts.enable = true;
    check-added-large-files.enable = true;
  };

  enterTest = ''
    rustc --version
    cargo --version
  '';
}
