/** Files, Memory and Collections of a Workspace. */
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import {
  found,
  hash,
  here,
  newId,
  once,
  refuse,
  Reply,
  same,
  stamp,
  workspaceRoute as ws,
  type Call,
  type Routes,
} from "./call.ts";
import type { Shelf } from "./world.ts";

const upload = `${ws}/uploads/:upload`;
const note = `${ws}/memory/notes/:note`;
const records = `${ws}/collections/:slug/records`;

/** How many Records an answer holds unless the request says otherwise. */
const DEFAULT_PAGE_LIMIT = 100;
const MAX_PAGE_LIMIT = 500;

const openCollection = (call: Call) => {
  const { shelf } = here(call);
  const collection = found(
    shelf.collections.find(({ slug }) => slug === call.params.slug),
  );
  return { shelf, collection };
};
/** Refuses a Record that breaks a Rule of its Collection. */
const keepRules = (
  shelf: Shelf,
  collection: Api.Collection,
  id: string | null,
  value: Api.JsonObject,
): void => {
  const others = shelf.records.filter(
    (record) => record.collection_id === collection.id && record.id !== id,
  );
  const violations = collection.rules.flatMap((rule) => {
    const field = rule.field_path;
    const broken =
      rule.kind === "required"
        ? value[field] === undefined && `${field} is required`
        : rule.kind === "unique"
          ? others.some((record) => same(record.data[field], value[field])) &&
            `${field} must be unique`
          : false;
    return broken
      ? [{ rule_id: rule.id, field_path: field, message: broken }]
      : [];
  });
  if (violations.length > 0) refuse(422, "RULE_VIOLATED", { violations });
};
/** RFC 7396, written apart from the code under test. */
const merge = (
  target: Api.JsonObject,
  patch: Api.JsonObject,
): Api.JsonObject => {
  const merged = Object.fromEntries(
    Object.entries(patch).map(([key, value]) => {
      const known = target[key];
      const nested = (entry: Api.Json | undefined) =>
        typeof entry === "object" && entry !== null && !Array.isArray(entry)
          ? entry
          : {};
      return [
        key,
        typeof value === "object" && value !== null && !Array.isArray(value)
          ? merge(nested(known), value)
          : value,
      ];
    }),
  );
  return Object.fromEntries(
    Object.entries({ ...target, ...merged }).filter(
      ([key]) => patch[key] !== null,
    ),
  );
};

export const libraryRoutes: Routes = {
  [`POST ${ws}/uploads`]: (call) => {
    here(call);
    const { headers } = call.sent;
    const id = newId(call.world);
    const type = /(?:^|,)filetype ([^,]*)/.exec(headers["upload-metadata"]);
    call.world.uploads[id] = {
      bytes: Buffer.alloc(0),
      length: Number(headers["upload-length"]),
      type: Buffer.from(type?.[1] ?? "", "base64").toString(),
    };
    return new Reply(201, { location: `${call.sent.url}/${id}` });
  },
  [`HEAD ${upload}`]: ({ world, params }) => {
    const { bytes, length } = found(world.uploads[params.upload]);
    return new Reply(200, {
      "upload-offset": String(bytes.length),
      "upload-length": String(length),
    });
  },
  [`PATCH ${upload}`]: ({ world, params, sent }) => {
    const kept = found(world.uploads[params.upload]);
    if (Number(sent.headers["upload-offset"]) !== kept.bytes.length)
      refuse(409, "UPLOAD_OFFSET_MISMATCH");
    kept.bytes = Buffer.concat([kept.bytes, sent.bytes ?? Buffer.alloc(0)]);
    return new Reply(204, { "upload-offset": String(kept.bytes.length) });
  },
  [`GET ${ws}/files`]: (call) => here(call).shelf.files,
  [`POST ${ws}/files`]: (call) => {
    const { shelf } = here(call);
    const { upload_id, path, expected_version } =
      call.body as Api.NewWorkspaceFile;
    const { bytes, type } = found(call.world.uploads[upload_id]);
    const known = shelf.files.find((file) => file.path === path);
    if (known?.version !== expected_version)
      refuse(409, "FILE_MOVED", { current_version: known?.version ?? 0 });
    const file = data.file({
      id: known?.id ?? newId(call.world),
      version: (known?.version ?? 0) + 1,
      workspace_id: call.params.ws,
      path,
      media_type: type || "application/octet-stream",
      size_bytes: bytes.length,
      sha256: hash(bytes),
      created_by: call.me,
      created_at: stamp(call.world),
    });
    shelf.files = [...shelf.files.filter((entry) => entry !== known), file];
    call.world.contents[`${file.id}@${file.version}`] = bytes;
    return file;
  },
  [`GET ${ws}/files/:file/versions/:version/content`]: (call) => {
    const { file, version } = call.params;
    const { media_type } = found(
      here(call).shelf.files.find(({ id }) => id === file),
    );
    return new Reply(
      200,
      { "content-type": media_type },
      found(call.world.contents[`${file}@${version}`]),
    );
  },

  [`GET ${ws}/memory/search`]: (call) => {
    const query = (call.query.get("q") ?? "").toLowerCase();
    const matched = here(call).shelf.notes.filter((note) =>
      JSON.stringify([note.title, note.body, note.tags])
        .toLowerCase()
        .includes(query),
    );
    return {
      notes: matched.slice(0, 20).map((note) => ({
        id: note.id,
        title: note.title,
        body: note.body,
        tags: note.tags,
        revision: note.revision,
        updated_at: note.updated_at,
      })),
      has_more: matched.length > 20,
    } satisfies Api.FoundNotes;
  },
  [`GET ${ws}/memory/notes`]: (call) => here(call).shelf.notes,
  [`POST ${ws}/memory/notes`]: (call) => {
    const { shelf } = here(call);
    const made = data.note({
      ...(call.body as Api.NewMemoryNote),
      id: newId(call.world),
      workspace_id: call.params.ws,
      updated_at: stamp(call.world),
    });
    shelf.notes.push(made);
    return made;
  },
  [`PATCH ${note}`]: (call) => {
    const { shelf } = here(call);
    const kept = found(shelf.notes.find(({ id }) => id === call.params.note));
    const { expected_revision, ...draft } = call.body as Api.MemoryNotePatch;
    if (expected_revision !== kept.revision) refuse(409, "NOTE_MOVED");
    return Object.assign(kept, draft, {
      revision: kept.revision + 1,
      updated_by_kind: "person",
      updated_at: stamp(call.world),
    });
  },
  [`DELETE ${note}`]: (call) => {
    const { shelf } = here(call);
    shelf.notes = shelf.notes.filter(({ id }) => id !== call.params.note);
  },

  [`GET ${ws}/collections`]: (call) => here(call).shelf.collections,
  [`POST ${ws}/collections`]: (call) => {
    const { shelf } = here(call);
    const { rules, ...asked } = call.body as Api.NewCollection;
    const made = data.collection({
      ...asked,
      id: newId(call.world),
      rules: rules.map((rule) => ({ ...rule, id: newId(call.world) })),
      created_at: stamp(call.world),
    });
    shelf.collections.push(made);
    return made;
  },
  [`GET ${records}`]: (call) => {
    const { shelf, collection } = openCollection(call);
    const limit = Number(call.query.get("limit") ?? DEFAULT_PAGE_LIMIT);
    const offset = Number(call.query.get("offset") ?? 0);
    if (!(limit >= 1 && limit <= MAX_PAGE_LIMIT) || !(offset >= 0))
      refuse(422, "INVALID_PAGE");
    return shelf.records
      .filter((record) => record.collection_id === collection.id)
      .slice(offset, offset + limit);
  },
  [`POST ${records}`]: (call) =>
    once(call, () => {
      const { shelf, collection } = openCollection(call);
      const { data: value } = call.body as Api.NewRecord;
      keepRules(shelf, collection, null, value);
      const at = stamp(call.world);
      const made = data.record({
        id: newId(call.world),
        collection_id: collection.id,
        data: value,
        created_at: at,
        updated_by: call.me,
        updated_at: at,
      });
      shelf.records.push(made);
      return made;
    }),
  [`PATCH ${records}/:record`]: (call) =>
    once(call, () => {
      const { shelf, collection } = openCollection(call);
      const kept = found(
        shelf.records.find(({ id }) => id === call.params.record),
      );
      const { patch, expected_version } = call.body as Api.RecordPatch;
      if (expected_version !== kept.version)
        refuse(409, "RECORD_MOVED", { current_version: kept.version });
      const value = merge(kept.data, patch);
      keepRules(shelf, collection, kept.id, value);
      return Object.assign(kept, {
        data: value,
        version: kept.version + 1,
        updated_by: call.me,
        updated_at: stamp(call.world),
      });
    }),
};
