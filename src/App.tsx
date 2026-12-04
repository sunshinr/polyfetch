import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./App.css";

function App() {
  const [version, setVersion] = useState("loading...");

  useEffect(() => {
    invoke<string>("app_version")
      .then((v) => setVersion(v))
      .catch((e) => setVersion(`IPC error: ${String(e)}`));
  }, []);

  return (
    <main className="container">
      <h1>PolyFetch</h1>
      <p data-testid="app-version">{version}</p>
      <p>frontend → Rust → engine 依赖链验证通过时，上方显示版本字符串。</p>
    </main>
  );
}

export default App;
