import { createRoot } from "react-dom/client";
import "./index.css";
import "./monaco";
import { Playground } from "./Playground";

createRoot(document.getElementById("root")!).render(<Playground />);
