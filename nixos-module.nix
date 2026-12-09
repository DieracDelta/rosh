# NixOS module: `programs.rosh.enable = true;` installs rosh and rosh-server
# and opens the UDP ports rosh-server listens on.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.rosh;
in
{
  options.programs.rosh = {
    enable = lib.mkEnableOption "rosh, the mobile shell (client and server)";

    package = lib.mkOption {
      type = lib.types.package;
      # Built by the system's own nixpkgs (or taken from it, where the
      # overlay is applied).
      default = pkgs.rosh or (pkgs.callPackage ./package.nix { });
      defaultText = lib.literalExpression "pkgs.rosh or (pkgs.callPackage ./package.nix { })";
      description = "The rosh package (provides `rosh` and `rosh-server`).";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Open the UDP ports rosh-server picks from (`portRange`).";
    };

    firewallInterfaces = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "tailscale0" ];
      description = ''
        Open the ports only on these interfaces (for example a VPN). Empty:
        on all interfaces.
      '';
    };

    portRange = lib.mkOption {
      type = lib.types.submodule {
        options = {
          from = lib.mkOption {
            type = lib.types.port;
            default = 60001;
          };
          to = lib.mkOption {
            type = lib.types.port;
            default = 60999;
          };
        };
      };
      default = { };
      description = ''
        UDP ports rosh-server binds (its default range; pass `-p` to choose
        others).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    networking.firewall = lib.mkIf cfg.openFirewall (
      if cfg.firewallInterfaces == [ ] then
        { allowedUDPPortRanges = [ cfg.portRange ]; }
      else
        {
          interfaces = lib.genAttrs cfg.firewallInterfaces (_: {
            allowedUDPPortRanges = [ cfg.portRange ];
          });
        }
    );
  };
}
