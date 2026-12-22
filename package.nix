{
  lib,
  rustPlatform,
  pkg-config,
  udev,
  libiio,
  libevdev,
}:

rustPlatform.buildRustPackage {
  pname = "inputplumber";
  version = (lib.importTOML ./Cargo.toml).package.version;

  # Build the code in this repository
  src = lib.cleanSource ./.;

  # Dependencies are pinned by Cargo.lock, so no hashes are needed here
  cargoLock = {
    lockFile = ./Cargo.lock;
    allowBuiltinFetchGit = true;
  };

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
  ];

  buildInputs = [
    udev
    libevdev
    libiio
  ];

  postInstall = ''
    cp -r rootfs/usr/* $out/
  '';

  meta = {
    description = "Input router and remapper daemon for Linux, with DualShock 4 changes";
    license = lib.licenses.gpl3Plus;
    platforms = lib.platforms.linux;
    mainProgram = "inputplumber";
  };
}
