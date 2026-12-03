const fs = require("fs");
const readline = require("readline");
const token = __GIRDER_TOKEN__;
const source = __GIRDER_SOURCE__;
const logs = [];
console.log = (...args) =>
  logs.push(args.map((item) => (typeof item === "string" ? item : JSON.stringify(item))).join(" "));
const waiters = new Map();
let seq = 0;
function emit(line) {
  fs.writeSync(1, line);
}
const tools = new Proxy(
  {},
  {
    get(_target, name) {
      if (typeof name !== "string") return undefined;
      return (args) =>
        new Promise((resolve, reject) => {
          const id = ++seq;
          waiters.set(id, { resolve, reject });
          emit(token + "CALL " + JSON.stringify({ id, name, arguments: args ?? {} }) + "\n");
        });
    },
  },
);
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const prefix = token + "RESULT ";
  if (!line.startsWith(prefix)) return;
  let message;
  try {
    message = JSON.parse(line.slice(prefix.length));
  } catch (error) {
    return;
  }
  const waiter = waiters.get(message.id);
  waiters.delete(message.id);
  if (!waiter) return;
  if (message.ok) waiter.resolve(message.result);
  else waiter.reject(new Error(message.error || "tool call failed"));
});
(async () => {
  try {
    const value = await eval("(async () => {\n" + source + "\n})()");
    emit(
      token +
        "DONE " +
        JSON.stringify({ ok: true, value: value === undefined ? null : value, logs }) +
        "\n",
    );
  } catch (error) {
    emit(
      token +
        "DONE " +
        JSON.stringify({ ok: false, error: String((error && error.message) || error), logs }) +
        "\n",
    );
  }
  process.exit(0);
})();
