local root = vim.fn.fnamemodify(debug.getinfo(1, "S").source:sub(2), ":p:h")
local target_dir = root .. "/renderer/target"
local is_windows = vim.fn.has("win32") == 1
local binary = "replay-sidecar" .. (is_windows and ".exe" or "")
local platforms = {
  Linux = { x86_64 = "linux-x86_64" },
  Darwin = { arm64 = "macos-aarch64", x86_64 = "macos-x86_64" },
  Windows = { x86_64 = "windows-x86_64.exe" },
}
local system = vim.uv.os_uname()
local platform = platforms[is_windows and "Windows" or system.sysname]
local artifact = platform and platform[system.machine]

if
  artifact
  and vim.uv.fs_stat(root .. "/.git")
  and vim.fn.executable("git") == 1
  and vim.fn.executable("curl") == 1
then
  local tag = vim.trim(vim.fn.system({ "git", "-C", root, "describe", "--tags", "--exact-match", "--match", "v*" }))
  if vim.v.shell_error == 0 then
    local release_dir = target_dir .. "/release"
    local dest = release_dir .. "/" .. binary
    local url = "https://github.com/smit4k/replay.nvim/releases/download/"
      .. vim.uri_encode(tag, "rfc3986")
      .. "/replay-renderer-"
      .. artifact

    vim.fn.mkdir(release_dir, "p")
    local fd, download = vim.uv.fs_mkstemp(dest .. ".XXXXXX")
    if fd then
      vim.uv.fs_close(fd)
      vim.fn.system({ "curl", "--fail", "--location", "--silent", "--show-error", "--output", download, url })
      if
        vim.v.shell_error == 0
        and vim.fn.getfsize(download) > 0
        and (is_windows or vim.uv.fs_chmod(download, tonumber("755", 8)))
        and vim.uv.fs_rename(download, dest)
      then
        return
      end
      vim.uv.fs_unlink(download)
    end
    vim.notify("Could not install the replay sidecar for " .. tag .. ". Building with Cargo.", vim.log.levels.WARN)
  end
end

if vim.fn.executable("cargo") ~= 1 then
  error("Cargo is required to build the replay sidecar. Install a Rust toolchain and retry.")
end
local output = vim.fn.system({
  "cargo",
  "build",
  "--release",
  "--locked",
  "--manifest-path",
  root .. "/renderer/Cargo.toml",
  "--target-dir",
  target_dir,
})
if vim.v.shell_error ~= 0 then
  error("Could not build the replay sidecar: " .. output)
end
