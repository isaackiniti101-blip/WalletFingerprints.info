{
  description = "Caddy server for the latest wallet fingerprints.json and txid lookups";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.treefmt-nix = {
    url = "github:numtide/treefmt-nix";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  # Provides `analyze` for the lookup script.
  inputs.data-collection = {
    url = "path:../data-collection";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      treefmt-nix,
      data-collection,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      treefmtFor =
        pkgs:
        (treefmt-nix.lib.evalModule pkgs {
          projectRootFile = "flake.nix";
          programs.nixfmt.enable = true;
          programs.ruff-format.enable = true;
          settings.formatter.caddy = {
            command = "${pkgs.bash}/bin/bash";
            options = [
              "-euc"
              ''
                for file in "$@"; do
                  ${pkgs.lib.getExe pkgs.caddy} fmt --overwrite "$file"
                done
              ''
              "--"
            ];
            includes = [
              "Caddyfile"
              "Caddyfile.*"
              "*.Caddyfile"
            ];
          };
        }).config.build;
    in
    {
      packages = forAllSystems (pkgs: {
        # Keep the plugin version in sync with the Dockerfile.
        caddy = pkgs.caddy.withPlugins {
          plugins = [
            "github.com/mholt/caddy-ratelimit@v0.1.1-0.20260612195517-5625512f24f6"
            "github.com/aksdb/caddy-cgi/v2@v2.2.7"
          ];
          hash = "sha256-WuBh4x/0nWtXlpFyam9InZYQ9WsoCNa3KZc6qw2zbgg=";
        };
        lookup = pkgs.writeShellApplication {
          name = "lookup";
          runtimeEnv.ANALYZE_BIN =
            pkgs.lib.getExe
              data-collection.packages.${pkgs.stdenv.hostPlatform.system}.scan;
          text = ''exec ${pkgs.lib.getExe pkgs.python3} -I ${./lookup/lookup.py} "$@"'';
        };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.caddy;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [ self.packages.${pkgs.stdenv.hostPlatform.system}.caddy ];
        };
      });

      formatter = forAllSystems (pkgs: (treefmtFor pkgs).wrapper);

      checks = forAllSystems (pkgs: {
        formatting = (treefmtFor pkgs).check self;
        lookup = pkgs.runCommand "lookup-test" { nativeBuildInputs = [ pkgs.python3 ]; } ''
          cd ${./lookup}
          python3 -B -m unittest -v test_lookup
          touch $out
        '';
        caddyfile =
          pkgs.runCommand "caddyfile-validate"
            {
              nativeBuildInputs = [ self.packages.${pkgs.stdenv.hostPlatform.system}.caddy ];
            }
            ''
              export HOME=$TMPDIR XDG_DATA_HOME=$TMPDIR XDG_CONFIG_HOME=$TMPDIR
              DOMAIN=localhost caddy validate --adapter caddyfile --config ${./Caddyfile}
              touch $out
            '';
      });
    };
}
