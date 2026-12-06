{ lib, stdenv, rustPlatform, pkg-config, sqlite, cacert, src }:
rustPlatform.buildRustPackage {
  pname = "discord-ai-bot";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = src;
    fileset = lib.fileset.unions [
      (src + "/Cargo.toml")
      (src + "/LICENSE")
      (src + "/Cargo.lock")
      (src + "/src")
      (src + "/templates")
    ];
  };
  cargoLock.lockFile = src + "/Cargo.lock";
  nativeBuildInputs = [ pkg-config rustPlatform.bindgenHook ];
  buildInputs = [ sqlite ];
  strictDeps = true;
  __darwinAllowLocalNetworking = stdenv.hostPlatform.isDarwin;
  preCheck = lib.optionalString stdenv.hostPlatform.isLinux ''
    export SSL_CERT_FILE="${cacert}/etc/ssl/certs/ca-bundle.crt"
  '';
  postInstall = ''
    install -Dm644 LICENSE "$out/share/licenses/discord-ai-bot/LICENSE"
    install -Dm644 templates/fonts/OFL.txt "$out/share/licenses/discord-ai-bot/Barlow-OFL.txt"
  '';
  meta = {
    description = "Self-hosted Discord AI mention bot";
    license = [ lib.licenses.mit lib.licenses.ofl ];
    mainProgram = "discord-ai-bot";
  };
}
