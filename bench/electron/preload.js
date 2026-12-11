const { contextBridge, ipcRenderer } = require("electron");

contextBridge.exposeInMainWorld("bench", {
  invoke: (command, payload) => ipcRenderer.invoke(command, payload),
});
