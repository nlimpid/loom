import { mount } from "nsh";
import { Window } from "nsh/desktop";
import { App } from "./src/App";

mount(() => (
  <Window id="main" title="loom">
    <App />
  </Window>
));
