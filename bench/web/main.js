const call = (command, payload) =>
  window.__TAURI__
    ? window.__TAURI__.core.invoke(command, payload)
    : (window.bench ?? window.ceri).invoke(command, payload);
const greet = (name) => call("greet", { name });

document.getElementById("greet").addEventListener("submit", async (event) => {
  event.preventDefault();
  document.getElementById("reply").textContent = await greet(document.getElementById("name").value);
});

const rows = document.getElementById("rows");
for (let i = 1; i <= 200; i++) {
  const row = document.createElement("li");
  row.innerHTML = `row ${i} <span>${(i * 37) % 100}</span>`;
  rows.append(row);
}

// the frame after this one can only start once the rows are drawn, and that is when the app says it painted
requestAnimationFrame(() =>
  requestAnimationFrame(() => call("painted", { visibility: document.visibilityState })),
);
