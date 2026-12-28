// A file with a top-level export is a module: this augments "augmented"
// (which doesn't exist) rather than declaring it.
export {};
declare module "augmented" {
  const value: 3;
  export default value;
}
