describe("replay commands", function()
  it("registers recording and video export", function()
    vim.cmd("runtime plugin/replay.lua")

    assert.equals(2, vim.fn.exists(":ReplayStart"))
    assert.equals(2, vim.fn.exists(":ReplayEnd"))
    assert.equals(2, vim.fn.exists(":ReplayStop"))
    assert.equals(2, vim.fn.exists(":ReplayRender"))
    assert.equals(0, vim.fn.exists(":ReplayOpen"))
  end)

  it("uses a lone MP4 path as the video destination", function()
    vim.cmd("runtime plugin/replay.lua")
    local ipc = require("replay.ipc")
    local start, request, notify = ipc.start, ipc.request, vim.notify
    local method, args
    ipc.start = function()
      return true
    end
    ipc.request = function(name, params)
      method, args = name, params
      return nil, "end test before starting capture"
    end
    vim.notify = function() end

    local ok, err = pcall(vim.cmd, "ReplayStart out.mp4")
    ipc.start, ipc.request, vim.notify = start, request, notify

    assert.is_true(ok, err)
    assert.equals("record_start", method)
    assert.equals(vim.fn.fnamemodify("out.nvimreplay", ":p"), args[1])
    assert.equals(vim.fn.fnamemodify("out.mp4", ":p"), args[4].output)
  end)
end)
