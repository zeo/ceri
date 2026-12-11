const greet = window.__TAURI__
  ? (name) => window.__TAURI__.core.invoke("greet", { name })
  : window.bench
    ? window.bench.greet
    : (name) => window.ceri.invoke("greet", { name });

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

// the first-paint probe looks for this block, so it goes in after the rows it should be drawn with
const marker = document.createElement("div");
marker.id = "marker";
document.body.append(marker);
