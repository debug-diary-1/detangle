// The longest matching prefix wins over "virtual:*" in host.d.ts.
declare module "virtual:pages/*" {
  const value: 2;
  export default value;
}
