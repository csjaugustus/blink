{ lib, self, ... }:
{
  flake.darwinModules.blink =
    { config, pkgs, ... }:
    let
      cfg = config.services.blink;
    in
    {
      imports = [ (import ./_blink-common.nix { inherit self; }) ];

      config = lib.mkIf cfg.enable {
        assertions = [
          {
            assertion = cfg.config == null || cfg.luaConfig.enable;
            message = "services.blink.config (init.lua) requires services.blink.luaConfig.enable = true.";
          }
        ];
        environment.systemPackages = [ cfg.finalPackage ];
        # TODO: Once nix-darwin supports it, prefer `launchd.agents.blink` so `system.primaryUser` is not needed.
        # See <https://github.com/nix-darwin/nix-darwin/issues/1255>
        launchd.user.agents.blink = {
          serviceConfig = {
            Label = "com.github.csjaugustus.blink";
            # The Mach service clients look up. launchd creates and holds the
            # port, so `blink send-cmd`/`query`/`subscribe` and the Lua module
            # keep working across a daemon restart rather than racing it to
            # register the name.
            MachServices = {
              "com.github.csjaugustus.blink" = true;
            };
            KeepAlive = {
              Crashed = true;
              SuccessfulExit = false;
            };
            Nice = -20;
            ProcessType = "Interactive";
            EnvironmentVariables = {
              # The blink.setup{...} in BLINK_LUA (init.lua) takes precedence
              # over the options in BLINK_CONFIG (blink.toml).
              BLINK_CONFIG = lib.mkIf (cfg.settings != null) (toString cfg.settingsFile);
              BLINK_LUA = lib.mkIf (cfg.config != null) (toString cfg.configFile);
              NO_COLOR = "1";
            };
            RunAtLoad = true;
            StandardOutPath = "/tmp/blink.log";
            StandardErrorPath = "/tmp/blink.err.log";
            Program = lib.getExe cfg.finalPackage;
          };
        };
      };
    };
}
