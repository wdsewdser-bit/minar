import { FakeBackend } from "./fakeBackend.ts";

// The test prepares the backend first and then starts the App.
const backend = new FakeBackend();
backend.install();
Object.assign(window, { backend, startApp: () => import("../../src/main.tsx").then(() => true) });
