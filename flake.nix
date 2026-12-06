{
  description = "Self-hosted Discord AI mention bot";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  inputs.nixpkgs-intel-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";

  outputs = { self, nixpkgs, nixpkgs-intel-darwin, ... }:
    let
      eachSystem = nixpkgs.lib.genAttrs [
        "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux"
      ];
      pkgsFor = system: import (if system == "x86_64-darwin" then nixpkgs-intel-darwin else nixpkgs) {
        inherit system;
      };
    in {
      packages = eachSystem (system: {
        default = (pkgsFor system).callPackage ./nix/package.nix {
          src = ./.;
        };
      });
      apps = eachSystem (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/discord-ai-bot";
        };
      });
      devShells = eachSystem (system:
        let pkgs = pkgsFor system;
        in {
          default = pkgs.mkShell {
            packages = with pkgs; [ cargo rustc rustfmt clippy pkg-config sqlite postgresql_18 ];
            nativeBuildInputs = [ pkgs.rustPlatform.bindgenHook ];
            DISCORD_AI_LOAD_DOTENV = "1";
          };
        });
      checks = eachSystem (system:
        let pkgs = pkgsFor system;
        in {
          inherit (self.packages.${system}) default;
        } // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          nixos = import ./nix/vm-test.nix { inherit pkgs; module = self.nixosModules.default; };
          postgres = import ./nix/postgres-test.nix { inherit pkgs; module = self.nixosModules.default; };
        });
      nixosModules.default = { pkgs, ... }: {
        imports = [ ./nix/module.nix ];
        services.discord-ai-bot.package = nixpkgs.lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      };
    };
}
