const { app, BrowserWindow, ipcMain } = require("electron");
const path = require("node:path");

ipcMain.handle("greet", (_event, name) => `hello ${name}`);

app.whenReady().then(() => {
  const window = new BrowserWindow({
    width: 900,
    height: 600,
    useContentSize: true,
    title: "bench",
    webPreferences: { preload: path.join(__dirname, "preload.js") },
  });
  const root = app.isPackaged ? process.resourcesPath : path.join(__dirname, "..");
  window.loadFile(path.join(root, "web", "index.html"));
});

app.on("window-all-closed", () => app.quit());
