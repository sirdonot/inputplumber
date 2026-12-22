{
  description = "InputPlumber with DualShock 4 changes";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
    in
    {
      packages = forAllSystems (system: {
        default = nixpkgs.legacyPackages.${system}.callPackage ./package.nix { };
      });

      # Makes services.inputplumber run this build
      nixosModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.services.inputplumber;
        in
        {
          options.services.inputplumber.userspace.enable = lib.mkEnableOption ''
            per-user settings in ~/.config/inputplumber, including the override folder'';

          config.services.inputplumber.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;

          config.systemd.services.inputplumber = lib.mkIf cfg.enable {
            # InputPlumber needs setfacl to hide the physical controller, and
            # NixOS services don't have it on PATH by default.
            path = [ pkgs.acl ];
            environment = lib.mkIf cfg.userspace.enable {
              INPUTPLUMBER_OVERRIDE_DIRS = lib.concatMapStringsSep ":" (
                user: "${user.home}/.config/inputplumber/override"
              ) (lib.filter (user: user.isNormalUser) (lib.attrValues config.users.users));
            };
          };

          # Creates each user's ~/.config/inputplumber/config.yaml if it is
          # missing, and keeps it applied
          config.systemd.user.services.inputplumber-userspace = lib.mkIf (cfg.enable && cfg.userspace.enable) {
            description = "Apply InputPlumber user settings";
            wantedBy = [ "default.target" ];
            # Not for system accounts, such as the one of the login screen
            unitConfig.ConditionUser = "!@system";
            serviceConfig = {
              ExecStartPre = "${config.services.inputplumber.package}/bin/inputplumber user init";
              ExecStart = "${config.services.inputplumber.package}/bin/inputplumber user watch";
              Restart = "on-failure";
            };
          };
        };
    };
}
