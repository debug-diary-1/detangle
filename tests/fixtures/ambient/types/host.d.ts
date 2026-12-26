declare module "host-api" {
  // An import inside the declaration: with the edge back from src/main.ts
  // this would be a cycle if a declaration counted as a runtime import.
  import { Main } from "../src/main";
  const api: Main;
  export default api;
}
declare module "virtual:*" {
  const value: 1;
  export default value;
}
declare module "~icons/*";
// A file type, not a module: no evidence that assets/missing.svg exists.
declare module "*.svg" {
  const url: string;
  export default url;
}
