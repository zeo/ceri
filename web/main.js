import { CeriBridgeError, runtimeInfo } from "../sdk/index.js";

const checks = new Map(
  [...document.querySelectorAll("[data-check]")].map((check) => [
    check.dataset.check,
    check,
  ]),
);

const runButton = document.querySelector("#run-check");
const buttonLabel = runButton.querySelector("span");
const runtimeLine = document.querySelector("#runtime-line");
const score = document.querySelector("#score");
const labels = { running: "Checking", pass: "Passed", fail: "Failed" };

function updateCheck(name, state, detail) {
  const check = checks.get(name);
  check.dataset.state = state;
  check.querySelector(".check__state").textContent = labels[state];
  check.querySelector(".check__detail").textContent = detail;
}

function checkModuleGraph() {
  return `Loaded ${new URL(import.meta.url).pathname}`;
}

function checkStorage() {
  const key = "ceri.continuity.launches";
  const stored = Number.parseInt(localStorage.getItem(key) || "0", 10);
  const launches = Number.isFinite(stored) ? stored + 1 : 1;

  localStorage.setItem(key, String(launches));

  if (localStorage.getItem(key) !== String(launches)) {
    throw new Error("Could not read back the saved value");
  }

  return `Saved and verified run ${launches}`;
}

async function checkRecoveryAsset() {
  const response = await fetch(new URL("./recovery.json", import.meta.url), {
    cache: "no-store",
  });

  if (!response.ok) {
    throw new Error(`Could not read recovery.json (HTTP ${response.status}).`);
  }

  const recovery = await response.json();

  if (
    recovery.status !== "armed" ||
    typeof recovery.strategy !== "string" ||
    !Array.isArray(recovery.preserves)
  ) {
    throw new Error("The recovery settings in recovery.json are invalid");
  }

  return "Read recovery.json from the app";
}

function faultMessage(fault) {
  if (fault instanceof CeriBridgeError && fault.code === "bridge-unavailable") {
    return "Open this page in the Ceri desktop app.";
  }
  return fault instanceof Error ? fault.message : "The check failed. Run it again.";
}

async function runContinuityCheck() {
  runButton.disabled = true;
  buttonLabel.textContent = "Checking";
  document.documentElement.dataset.outcome = "running";
  score.textContent = `0 / ${checks.size}`;

  for (const name of checks.keys()) {
    updateCheck(name, "running", "");
  }

  updateCheck("module", "pass", checkModuleGraph());

  try {
    updateCheck("storage", "pass", checkStorage());
  } catch (fault) {
    updateCheck("storage", "fail", faultMessage(fault));
  }

  try {
    updateCheck("asset", "pass", await checkRecoveryAsset());
  } catch (fault) {
    updateCheck("asset", "fail", faultMessage(fault));
  }

  try {
    const info = await runtimeInfo();
    const session = info.session ? `Session ${info.session.slice(0, 8)}` : "Ceri";
    const state = info.recovery === "degraded" ? "fail" : "pass";

    runtimeLine.textContent = info.engine;
    updateCheck("runtime", state, `${session} is ${info.recovery}`);
  } catch (fault) {
    runtimeLine.textContent = "Ceri";
    updateCheck("runtime", "fail", faultMessage(fault));
  }

  const passed = document.querySelectorAll('[data-state="pass"]').length;
  score.textContent = `${passed} / ${checks.size}`;
  document.documentElement.dataset.outcome =
    passed === checks.size ? "ready" : "attention";
  runButton.disabled = false;
  buttonLabel.textContent = "Run again";
}

runButton.addEventListener("click", runContinuityCheck);
runContinuityCheck();
