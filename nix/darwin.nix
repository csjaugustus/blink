{ lib, self, ... }:
{
  flake.darwinModules.fih =
    { config, pkgs, ... }:
    let
      cfg = config.services.fih;
    in
    {
      imports = [ (import ./_fih-common.nix { inherit self; }) ];

      config = lib.mkIf cfg.enable {
        assertions = [
          {
            assertion = cfg.config == null || cfg.luaConfig.enable;
            message = "services.fih.config (init.lua) requires services.fih.luaConfig.enable = true.";
          }
        ];
        environment.systemPackages = [ cfg.finalPackage ];
        # TODO: Once nix-darwin supports it, prefer `launchd.agents.fih` so `system.primaryUser` is not needed.
        # See <https://github.com/nix-darwin/nix-darwin/issues/1255>
        launchd.user.agents.fih = {
          serviceConfig = {
            Label = "com.github.csjaugustus.fih";
            # The Mach service clients look up. launchd creates and holds the
            # port, so `fih send-cmd`/`query`/`subscribe` and the Lua module
            # keep working across a daemon restart rather than racing it to
            # register the name.
            MachServices = {
              "com.github.csjaugustus.fih" = true;
            };
            KeepAlive = {
              Crashed = true;
              SuccessfulExit = false;
            };
            Nice = -20;
            ProcessType = "Interactive";
            EnvironmentVariables = {
              # The fih.setup{...} in FIH_LUA (init.lua) takes precedence
              # over the options in FIH_CONFIG (fih.toml).
              FIH_CONFIG = lib.mkIf (cfg.settings != null) (toString cfg.settingsFile);
              FIH_LUA = lib.mkIf (cfg.config != null) (toString cfg.configFile);
              NO_COLOR = "1";
            };
            RunAtLoad = true;
            StandardOutPath = "/tmp/fih.log";
            StandardErrorPath = "/tmp/fih.err.log";
            Program = lib.getExe cfg.finalPackage;
          };
        };
      };
    };
}
