const { contextBridge, ipcRenderer } = require("electron");

contextBridge.exposeInMainWorld("bench", {
  greet: (name) => ipcRenderer.invoke("greet", name),
});
