"use strict";
// Girder host for @deepseek-ai/dsh-code-runtime-worker-thread.
// The main thread is the supervisor (stdin/stdout JSON lines). The worker thread runs the
// type-stripped program. Intrinsics are captured before model code runs.

const workerThreads = require("node:worker_threads");
const nodeUtil = require("node:util");

const ReflectApply = Reflect.apply;
const ObjectCreate = Object.create;
const ObjectDefineProperty = Object.defineProperty;
const ObjectGetPrototypeOf = Object.getPrototypeOf;
const ObjectHasOwn = Object.hasOwn;
const ObjectKeys = Object.keys;
const ObjectPrototype = Object.prototype;
const ArrayIsArray = Array.isArray;
const ArrayPrototype = Array.prototype;
const ArrayPush = Array.prototype.push;
const ArrayPop = Array.prototype.pop;
const ArrayJoin = Array.prototype.join;
const ReflectOwnKeys = Reflect.ownKeys;
const PropertyIsEnumerable = Object.prototype.propertyIsEnumerable;
const NumberIsFinite = Number.isFinite;
const NumberIsSafeInteger = Number.isSafeInteger;
const ObjectIs = Object.is;
const StringFn = String;
const ErrorCapture = Error;
const SetCapture = Set;
const SetAdd = Set.prototype.add;
const SetHas = Set.prototype.has;
const MapCapture = Map;
const MapSet = Map.prototype.set;
const MapGet = Map.prototype.get;
const MapDelete = Map.prototype.delete;
const inspect = nodeUtil.inspect;

const STRIP_PREFIX = "async function __dsh_program__() {\n";
const STRIP_SUFFIX = "\n}";
const INSPECT_OPTIONS = { depth: 4, maxArrayLength: 100, maxStringLength: 10000 };
const CONSOLE_LEVELS = ["log", "info", "warn", "error", "debug"];

function call(fn, thisArg, args) {
	return ReflectApply(fn, thisArg, args);
}

function append(target, value) {
	call(ArrayPush, target, [value]);
}

function takeLast(target) {
	return call(ArrayPop, target, []);
}

function defineData(target, key, value) {
	const descriptor = ObjectCreate(null);
	descriptor.value = value;
	descriptor.enumerable = true;
	descriptor.configurable = true;
	descriptor.writable = true;
	ObjectDefineProperty(target, key, descriptor);
}

function jsonStringBytesUpTo(text, maxBytes) {
	if (maxBytes < 2) return undefined;
	let bytes = 2;
	for (let index = 0; index < text.length; ) {
		const codePoint = call(String.prototype.codePointAt, text, [index]);
		const width = codePoint > 0xffff ? 2 : 1;
		const character = call(String.prototype.slice, text, [index, index + width]);
		bytes += serializedCharacterBytes(character);
		if (bytes > maxBytes) return undefined;
		index += width;
	}
	return bytes;
}

function serializedCharacterBytes(character) {
	if (character.length === 2) return 4;
	if (character === '"' || character === "\\") return 2;
	const code = call(String.prototype.charCodeAt, character, [0]);
	if (code >= 0xd800 && code <= 0xdfff) return 6;
	if (code < 0x20) return code === 0x08 || code === 0x09 || code === 0x0a || code === 0x0c || code === 0x0d ? 2 : 6;
	return Buffer.byteLength(character);
}

function truncateJsonStringBytes(text, maxBytes) {
	if (maxBytes < 2) return "";
	let bytes = 2;
	let end = 0;
	for (let index = 0; index < text.length; ) {
		const codePoint = call(String.prototype.codePointAt, text, [index]);
		const width = codePoint > 0xffff ? 2 : 1;
		const character = call(String.prototype.slice, text, [index, index + width]);
		const cost = serializedCharacterBytes(character);
		if (bytes + cost > maxBytes) break;
		bytes += cost;
		end += width;
		index += width;
	}
	return end === text.length ? text : call(String.prototype.slice, text, [0, end]);
}

function jsonValueBytesUpTo(value, maxBytes) {
	let bytes = 0;
	const tasks = [{ kind: "value", value }];
	while (tasks.length > 0) {
		const task = takeLast(tasks);
		if (task.kind === "value") {
			const current = task.value;
			if (current === null) {
				bytes += 4;
			} else if (typeof current === "string") {
				const stringBytes = jsonStringBytesUpTo(current, maxBytes - bytes);
				if (stringBytes === undefined) return undefined;
				bytes += stringBytes;
			} else if (typeof current === "number") {
				bytes += Buffer.byteLength(StringFn(current));
			} else if (typeof current === "boolean") {
				bytes += current ? 4 : 5;
			} else if (ArrayIsArray(current)) {
				bytes += 2;
				if (current.length > 0) append(tasks, { kind: "array", value: current, index: 0 });
			} else {
				bytes += 2;
				const keys = ObjectKeys(current);
				if (keys.length > 0) append(tasks, { kind: "object", value: current, keys, index: 0 });
			}
			if (bytes > maxBytes) return undefined;
			continue;
		}
		if (task.index > 0) {
			bytes += 1;
			if (bytes > maxBytes) return undefined;
		}
		if (task.kind === "array") {
			const item = task.value[task.index];
			if (item === undefined) return undefined;
			if (task.index + 1 < task.value.length) append(tasks, { kind: "array", value: task.value, index: task.index + 1 });
			append(tasks, { kind: "value", value: item });
			continue;
		}
		const key = task.keys[task.index];
		const keyBytes = jsonStringBytesUpTo(key, maxBytes - bytes);
		if (keyBytes === undefined) return undefined;
		bytes += keyBytes + 1;
		if (bytes > maxBytes) return undefined;
		const item = task.value[key];
		if (item === undefined) return undefined;
		if (task.index + 1 < task.keys.length) append(tasks, { kind: "object", value: task.value, keys: task.keys, index: task.index + 1 });
		append(tasks, { kind: "value", value: item });
	}
	return bytes;
}

function enumerableStringKeys(value) {
	const keys = ReflectOwnKeys(value);
	const names = [];
	for (let index = 0; index < keys.length; index++) {
		const key = keys[index];
		if (typeof key !== "string" || !call(PropertyIsEnumerable, value, [key])) return undefined;
		append(names, key);
	}
	return names;
}

function snapshotCodeJsonValue(value) {
	const active = new SetCapture();
	let root;
	let rootSet = false;
	const tasks = [{ value, set(item) { root = item; rootSet = true; } }];
	while (tasks.length > 0) {
		const task = takeLast(tasks);
		const current = task.value;
		if (current === null || typeof current === "boolean" || typeof current === "string") {
			task.set(current);
			continue;
		}
		if (typeof current === "number") {
			if (!NumberIsFinite(current) || ObjectIs(current, -0)) return undefined;
			task.set(current);
			continue;
		}
		if (typeof current !== "object") return undefined;
		if (call(SetHas, active, [current])) return undefined;
		if (ArrayIsArray(current)) {
			if (ObjectGetPrototypeOf(current) !== ArrayPrototype) return undefined;
			if (ReflectOwnKeys(current).length !== current.length + 1) return undefined;
			for (let index = 0; index < current.length; index++) {
				if (!ObjectHasOwn(current, index)) return undefined;
			}
			const target = [];
			task.set(target);
			call(SetAdd, active, [current]);
			for (let index = current.length - 1; index >= 0; index--) {
				const slot = index;
				append(tasks, {
					value: current[slot],
					set(item) { defineData(target, slot, item); },
				});
			}
			continue;
		}
		const prototype = ObjectGetPrototypeOf(current);
		if (prototype !== ObjectPrototype && prototype !== null) return undefined;
		const names = enumerableStringKeys(current);
		if (names === undefined) return undefined;
		const target = ObjectCreate(null);
		task.set(target);
		call(SetAdd, active, [current]);
		for (let index = names.length - 1; index >= 0; index--) {
			const key = names[index];
			append(tasks, {
				value: current[key],
				set(item) { defineData(target, key, item); },
			});
		}
	}
	return rootSet ? root : undefined;
}

function encodeWorkerJson(value) {
	const wire = [];
	const pending = [value];
	while (pending.length > 0) {
		const current = takeLast(pending);
		if (current === null || typeof current === "boolean" || typeof current === "number" || typeof current === "string") {
			append(wire, current);
			continue;
		}
		if (ArrayIsArray(current)) {
			append(wire, { kind: "array", length: current.length });
			for (let index = current.length - 1; index >= 0; index--) append(pending, current[index]);
			continue;
		}
		const keys = ObjectKeys(current);
		append(wire, { kind: "object", keys });
		for (let index = keys.length - 1; index >= 0; index--) append(pending, current[keys[index]]);
	}
	return wire;
}

function decodeWorkerJson(input) {
	if (!ArrayIsArray(input) || input.length === 0) return undefined;
	const frames = [];
	let root;
	let rootAssigned = false;
	function attach(value) {
		const parent = frames[frames.length - 1];
		if (!parent) {
			if (rootAssigned) return false;
			root = value;
			rootAssigned = true;
			return true;
		}
		if (parent.kind === "array") {
			if (parent.items.length >= parent.length) return false;
			defineData(parent.items, parent.items.length, value);
		} else {
			if (parent.items.length >= parent.keys.length) return false;
			append(parent.items, value);
		}
		return true;
	}
	function closeFinished() {
		while (frames.length > 0) {
			const current = frames[frames.length - 1];
			const full = current.kind === "array" ? current.items.length === current.length : current.items.length === current.keys.length;
			if (!full) return true;
			takeLast(frames);
			let value;
			if (current.kind === "array") value = current.items;
			else {
				value = ObjectCreate(null);
				for (let index = 0; index < current.keys.length; index++) defineData(value, current.keys[index], current.items[index]);
			}
			if (!attach(value)) return false;
		}
		return true;
	}
	for (let tokenIndex = 0; tokenIndex < input.length; tokenIndex++) {
		const token = input[tokenIndex];
		const remaining = input.length - tokenIndex - 1;
		let ready;
		let frame;
		if (token === null || typeof token === "boolean" || typeof token === "string") ready = token;
		else if (typeof token === "number") {
			if (!NumberIsFinite(token) || ObjectIs(token, -0)) return undefined;
			ready = token;
		} else if (token && typeof token === "object" && !ArrayIsArray(token)) {
			const kind = token.kind;
			const own = ReflectOwnKeys(token);
			if (kind === "array" && own.length === 2 && ObjectHasOwn(token, "kind") && ObjectHasOwn(token, "length")) {
				const length = token.length;
				if (typeof length !== "number" || !NumberIsSafeInteger(length) || length < 0) return undefined;
				if (length > remaining) return undefined;
				if (length === 0) ready = [];
				else frame = { kind: "array", items: [], length };
			} else if (kind === "object" && own.length === 2 && ObjectHasOwn(token, "kind") && ObjectHasOwn(token, "keys") && ArrayIsArray(token.keys)) {
				const keys = token.keys;
				const seen = new SetCapture();
				for (let index = 0; index < keys.length; index++) {
					if (typeof keys[index] !== "string" || call(SetHas, seen, [keys[index]])) return undefined;
					call(SetAdd, seen, [keys[index]]);
				}
				if (keys.length > remaining) return undefined;
				if (keys.length === 0) ready = ObjectCreate(null);
				else frame = { kind: "object", items: [], keys };
			} else return undefined;
		} else return undefined;
		if (ready !== undefined) {
			if (!attach(ready)) return undefined;
		}
		if (frame) append(frames, frame);
		if (!closeFinished()) return undefined;
	}
	return frames.length === 0 ? root : undefined;
}

function parseWorkerMessage(raw) {
	if (typeof raw !== "object" || raw === null) return undefined;
	switch (raw.type) {
		case "call": {
			if (typeof raw.id !== "number" || typeof raw.global !== "string" || typeof raw.name !== "string") return undefined;
			const message = { type: "call", id: raw.id, global: raw.global, name: raw.name };
			if (ObjectHasOwn(raw, "args")) message.args = raw.args;
			return message;
		}
		case "log":
			if (typeof raw.text !== "string") return undefined;
			return { type: "log", text: raw.text };
		case "output-limit":
			return { type: "output-limit" };
		case "done": {
			if (raw.error === undefined) {
				const message = { type: "done" };
				if (raw.value !== undefined) message.value = raw.value;
				return message;
			}
			const error = raw.error;
			if (typeof error !== "object" || error === null) return undefined;
			const kind = error.kind;
			const message = error.message;
			if ((kind !== "exception" && kind !== "invalid-output" && kind !== "output-limit") || typeof message !== "string") return undefined;
			return { type: "done", error: { kind, message } };
		}
		default:
			return undefined;
	}
}

class LogBuffer {
	constructor(maxBytes, sink, onLimit) {
		this.maxBytes = maxBytes;
		this.sink = sink;
		this.onLimit = onLimit;
		this.bytes = 2;
		this.entries = 0;
		this.truncated = false;
	}
	push(text) {
		if (this.truncated) return;
		const separatorBytes = this.entries > 0 ? 1 : 0;
		const availableBytes = this.maxBytes - this.bytes - separatorBytes;
		const stringBytes = jsonStringBytesUpTo(text, availableBytes);
		if (stringBytes === undefined) {
			this.truncated = true;
			const prefix = truncateJsonStringBytes(text, availableBytes);
			if (prefix.length > 0) {
				const prefixBytes = jsonStringBytesUpTo(prefix, availableBytes);
				if (prefixBytes !== undefined) {
					this.bytes += prefixBytes + separatorBytes;
					this.entries += 1;
					this.sink(prefix);
				}
			}
			this.onLimit();
			return;
		}
		this.bytes += stringBytes + separatorBytes;
		this.entries += 1;
		this.sink(text);
	}
	remainingOutputBytes() {
		return this.maxBytes - this.bytes;
	}
}

function makeConsoleShim(logs) {
	const shim = ObjectCreate(null);
	const render = (args) => {
		const parts = [];
		for (let index = 0; index < args.length; index++) {
			const arg = args[index];
			append(parts, typeof arg === "string" ? arg : inspect(arg, INSPECT_OPTIONS));
		}
		return call(ArrayJoin, parts, [" "]);
	};
	for (const level of CONSOLE_LEVELS) {
		defineData(shim, level, (...args) => { logs.push(render(args)); });
	}
	return shim;
}

function captureStreamWrites(logs, stream) {
	const original = stream.write;
	stream.write = (chunk, ...rest) => {
		logs.push(typeof chunk === "string" ? chunk : StringFn(chunk));
		const callback = [rest[0], rest[1]].find((arg) => typeof arg === "function");
		if (callback) queueMicrotask(() => { callback(null); });
		return true;
	};
	return () => { stream.write = original; };
}

function outputLimit(maxOutputBytes) {
	return { error: { kind: "output-limit", message: `outer output exceeded ${maxOutputBytes} bytes` } };
}

function prepareFailure(kind, message, remainingOutputBytes, maxOutputBytes) {
	if (jsonStringBytesUpTo(message, remainingOutputBytes) === undefined) return outputLimit(maxOutputBytes);
	return { error: { kind, message } };
}

function prepareCompletion(value, remainingOutputBytes, maxOutputBytes) {
	if (value === undefined) return {};
	let snapshot;
	try { snapshot = snapshotCodeJsonValue(value); } catch { snapshot = undefined; }
	if (snapshot === undefined) return prepareFailure("invalid-output", "program completion must be lossless JSON", remainingOutputBytes, maxOutputBytes);
	if (jsonValueBytesUpTo(snapshot, remainingOutputBytes) === undefined) return outputLimit(maxOutputBytes);
	return { value: encodeWorkerJson(snapshot) };
}

function prepareException(error, remainingOutputBytes, maxOutputBytes) {
	let message;
	try {
		const detail = error instanceof ErrorCapture ? error.stack ?? error.message : error;
		message = typeof detail === "string" ? detail : StringFn(detail);
	} catch {
		message = "program threw an unrenderable value";
	}
	return prepareFailure("exception", message, remainingOutputBytes, maxOutputBytes);
}

function makeBindingErrorClass(descriptor) {
	return class BindingCallError extends ErrorCapture {
		constructor(memberName, message) {
			super(message);
			defineData(this, "name", descriptor.name);
			defineData(this, descriptor.memberNameProperty, memberName);
		}
	};
}

function bindingFailure(errorClass, memberName, message) {
	return errorClass ? new errorClass(memberName, message) : new ErrorCapture(message);
}

function makeBindingErrorClasses(data) {
	const classes = new MapCapture();
	for (const namespace of data.namespaces) {
		if (namespace.errorClass) call(MapSet, classes, [namespace.global, makeBindingErrorClass(namespace.errorClass)]);
	}
	return classes;
}

function wireReplies(port, pending) {
	port.on("message", (message) => {
		if (!message || message.type !== "reply") return;
		const entry = call(MapGet, pending, [message.id]);
		if (!entry) return;
		call(MapDelete, pending, [message.id]);
		if (message.ok) {
			const value = decodeWorkerJson(message.value);
			if (value === undefined) entry.reject(new ErrorCapture("binding resolution must be lossless JSON"));
			else entry.resolve(value);
		} else {
			entry.reject(new ErrorCapture(message.message));
		}
	});
}

function makeNamespaces(data, port, pending, nextId, errorClasses) {
	const namespaces = [];
	for (const declared of data.namespaces) {
		const errorClass = call(MapGet, errorClasses, [declared.global]);
		const namespace = ObjectCreate(null);
		for (const name of declared.names) {
			defineData(namespace, name, (args) => {
				let detached;
				try { detached = snapshotCodeJsonValue(args); } catch { detached = undefined; }
				if (detached === undefined) return Promise.reject(bindingFailure(errorClass, name, "binding arguments must be lossless JSON"));
				return new Promise((resolve, rejectPromise) => {
					const id = nextId.value++;
					call(MapSet, pending, [id, {
						resolve,
						reject(error) {
							const message = error instanceof ErrorCapture ? error.message : StringFn(error);
							rejectPromise(bindingFailure(errorClass, name, message));
						},
					}]);
					try {
						port.postMessage({ type: "call", id, global: declared.global, name, args: encodeWorkerJson(detached) });
					} catch (error) {
						call(MapDelete, pending, [id]);
						const message = `binding arguments must be structured-cloneable: ${error instanceof ErrorCapture ? error.message : StringFn(error)}`;
						reject(bindingFailure(errorClass, name, message));
					}
				});
			});
		}
		append(namespaces, namespace);
	}
	return namespaces;
}

async function runWorkerMain(port, data) {
	const logs = new LogBuffer(data.maxOutputBytes, (text) => { port.postMessage({ type: "log", text }); }, () => { port.postMessage({ type: "output-limit" }); });
	captureStreamWrites(logs, process.stdout);
	captureStreamWrites(logs, process.stderr);
	const pending = new MapCapture();
	wireReplies(port, pending);
	const nextId = { value: 1 };
	const errorClasses = makeBindingErrorClasses(data);
	const namespaces = makeNamespaces(data, port, pending, nextId, errorClasses);
	const errorClassParameters = [];
	const errorClassValues = [];
	for (const namespace of data.namespaces) {
		if (!namespace.errorClass) continue;
		append(errorClassParameters, namespace.errorClass.name);
		append(errorClassValues, call(MapGet, errorClasses, [namespace.global]));
	}
	const consoleShim = makeConsoleShim(logs);
	let done;
	try {
		const AsyncFunction = (async () => {}).constructor;
		const fn = new AsyncFunction(...data.namespaces.map((namespace) => namespace.global), ...errorClassParameters, "console", `'use strict';\n${data.code}`);
		const value = await fn(...namespaces, ...errorClassValues, consoleShim);
		done = { type: "done", ...prepareCompletion(value, logs.remainingOutputBytes(), data.maxOutputBytes) };
	} catch (error) {
		done = { type: "done", ...prepareException(error, logs.remainingOutputBytes(), data.maxOutputBytes) };
	}
	port.postMessage(done);
}

function runWorker() {
	const port = workerThreads.parentPort;
	let running = false;
	const ready = setInterval(() => { port.postMessage({ type: "worker-ready" }); }, 20);
	port.postMessage({ type: "worker-ready" });
	port.on("message", (message) => {
		if (message && message.type === "start" && !running) {
			running = true;
			clearInterval(ready);
			runWorkerMain(port, workerThreads.workerData).catch((error) => {
				port.postMessage({ type: "done", error: { kind: "exception", message: error instanceof ErrorCapture ? error.stack || error.message : StringFn(error) } });
			});
			return;
		}
	});
}

function send(value) {
	try {
		process.stdout.write(`${JSON.stringify(value)}\n`);
	} catch {
		// A hostile payload that cannot be framed is dropped, same as a thrown message handler.
	}
}

function runSupervisor() {
	const readline = require("node:readline");
	const { stripTypeScriptTypes } = require("node:module");
	const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
	let worker = null;
	let booted = false;
	let programStarted = false;
	rl.on("line", (line) => {
		if (!booted) {
			booted = true;
			startWorker(line, stripTypeScriptTypes);
			return;
		}
		if (!worker) return;
		let message;
		try { message = JSON.parse(line); } catch { return; }
		if (!message || typeof message !== "object") return;
		if (message.type === "terminate") {
			worker.terminate();
			return;
		}
		if (message.type === "reply") worker.postMessage(message);
	});
	rl.on("close", () => {
		if (worker) worker.terminate();
	});

	function startWorker(line, strip) {
		let boot;
		try { boot = JSON.parse(line); } catch (error) {
			send({ type: "spawn-error", message: error instanceof ErrorCapture ? error.message : StringFn(error) });
			return;
		}
		let code;
		try {
			const stripped = strip(STRIP_PREFIX + boot.code + STRIP_SUFFIX);
			if (!stripped.startsWith(STRIP_PREFIX) || !stripped.endsWith(STRIP_SUFFIX)) {
				send({ type: "strip-error", message: "type strip did not preserve the program wrapper" });
				return;
			}
			code = stripped.slice(STRIP_PREFIX.length, stripped.length - STRIP_SUFFIX.length);
		} catch (error) {
			send({ type: "strip-error", message: error instanceof ErrorCapture ? error.message : StringFn(error) });
			return;
		}
		try {
			worker = new workerThreads.Worker(__filename, {
				workerData: { code, namespaces: boot.namespaces, maxOutputBytes: boot.maxOutputBytes },
				env: {},
				execArgv: [],
				resourceLimits: { maxOldGenerationSizeMb: boot.maxOldGenerationSizeMb },
				stdout: true,
				stderr: true,
			});
		} catch (error) {
			send({ type: "spawn-error", message: error instanceof ErrorCapture ? error.message : StringFn(error) });
			return;
		}
		const eluTimer = setInterval(() => {
			try {
				const elu = worker.performance.eventLoopUtilization();
				send({ type: "elu", active: elu.active });
			} catch {
				clearInterval(eluTimer);
			}
		}, 25);
		worker.stdout.on("data", (chunk) => { send({ type: "stray", text: chunk.toString("utf8") }); });
		worker.stderr.on("data", (chunk) => { send({ type: "stray", text: chunk.toString("utf8") }); });
		worker.on("message", (raw) => {
			if (raw && raw.type === "worker-ready") {
				if (!programStarted) {
					programStarted = true;
					worker.postMessage({ type: "start" });
				}
				return;
			}
			const message = parseWorkerMessage(raw);
			if (!message) return;
			send({ type: "port", message });
		});
		worker.on("error", (error) => { send({ type: "worker-error", message: error.message }); });
		worker.on("exit", (code) => {
			clearInterval(eluTimer);
			send({ type: "exit", code });
		});
		send({ type: "started" });
	}
}

if (workerThreads.isMainThread) runSupervisor();
else runWorker();
