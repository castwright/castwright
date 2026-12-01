// R9 spike: dockview inside Tauri. Panels shaped like Castwright's (scenes, mixer, a URL panel).
// ?selftest=1 drives pop-out / layout round-trips itself and reports to the Rust side.
import { createDockview, type DockviewApi, type IContentRenderer } from "dockview-core";
import { invoke } from "@tauri-apps/api/core";

const loads = () => +(localStorage.getItem("probeLoads") || 0);

function component(name: string): IContentRenderer {
  const element = document.createElement("div");
  element.style.cssText = "height:100%;color:#ddd;padding:8px;box-sizing:border-box";
  if (name === "url") {
    const f = document.createElement("iframe");
    f.src = "/probe.html";
    f.style.cssText = "border:0;width:100%;height:100%";
    element.style.padding = "0";
    element.append(f);
  } else if (name === "scenes") {
    for (const s of ["Scope Camera", "Overhead Camera", "Board View", "Terminal"]) {
      const b = document.createElement("button");
      b.textContent = s; b.style.margin = "4px";
      element.append(b);
    }
  } else {
    element.textContent = `${name} panel`;
  }
  return { element, init() {} };
}

const api: DockviewApi = createDockview(document.getElementById("dock")!, {
  createComponent: (o) => component(o.name),
  popoutUrl: "/popout.html",
});
api.addPanel({ id: "scenes", component: "scenes", title: "Scenes" });
api.addPanel({ id: "mixer", component: "mixer", title: "Mixer", position: { referencePanel: "scenes", direction: "below" } });
api.addPanel({ id: "chat", component: "url", title: "Chat", renderer: "always", position: { referencePanel: "scenes", direction: "right" } });

const status = (s: string) => (document.getElementById("status")!.textContent = s);
const popChat = () => api.addPopoutGroup(api.getPanel("chat")!);
document.getElementById("pop")!.onclick = () => popChat();
document.getElementById("save")!.onclick = () => { localStorage.setItem("layout", JSON.stringify(api.toJSON())); status("saved"); };
document.getElementById("restore")!.onclick = () => { api.fromJSON(JSON.parse(localStorage.getItem("layout")!)); status("restored"); };

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const report = (m: string) => invoke("report", { msg: m }).catch(() => console.log(m));

async function selftest() {
  localStorage.setItem("probeLoads", "0");
  api.getPanel("chat")!.api.setActive();
  await sleep(1500);
  report(`start: iframe loads=${loads()}`);

  const chat = api.getPanel("chat")!;
  chat.api.moveTo({ group: api.getPanel("mixer")!.group, position: "right" });
  await sleep(1000);
  report(`move within window: iframe loads=${loads()} (reload if > previous)`);

  const before = loads();
  const ok = await popChat();
  await sleep(2500);
  const wins: string[] = await invoke("windows");
  report(`popout: addPopoutGroup=${ok} native windows=${JSON.stringify(wins)} iframe loads=${loads()} (was ${before})`);

  const layout = api.toJSON() as any;
  report(`toJSON: grid groups=${Object.keys(layout.panels).length} popoutGroups=${(layout.popoutGroups || []).length}`);

  api.clear();
  await sleep(1000);
  api.fromJSON(layout);
  await sleep(3000);
  const wins2: string[] = await invoke("windows");
  report(`fromJSON restore: popoutGroups=${(api.toJSON() as any).popoutGroups?.length ?? 0} native windows=${JSON.stringify(wins2)} iframe loads=${loads()}`);
  await invoke("finish");
}
if (new URLSearchParams(location.search).has("selftest")) selftest();
