// Seed data and Atlas-like least-privilege users for local MongoDB tests.
// Runs automatically on first start of `mongodb` (via /docker-entrypoint-initdb.d)
// and explicitly on `mongodb-rs` via `dev/init-mongo/init-rs.sh`.
// Safe to re-run: checks for existing users, collections, and views before creating.
//
// Korean text is written as \uXXXX escapes so no Hangul appears in the repository,
// matching dev/init/02_seed.sql; the English comment on each document says what it reads.

const adminDb = db.getSiblingDB("admin");

if (!adminDb.getUser("datarig")) {
  // Mirror typical Atlas M0/Flex app users: readWrite on named DBs only, no cluster-wide
  // listDatabases privilege (tests `authorizedDatabases: true` and fallback behaviour).
  adminDb.createUser({
    user: "datarig",
    pwd: "datarig",
    roles: [
      { role: "readWrite", db: "datarig" },
      { role: "readWrite", db: "shop" },
    ],
  });
}

if (!adminDb.getUser("datarig_ro")) {
  // Read-only account scoped to `shop` only (for `connectionStatus` read-only proof tests).
  adminDb.createUser({
    user: "datarig_ro",
    pwd: "datarig_ro",
    roles: [{ role: "read", db: "shop" }],
  });
}

const shopDb = db.getSiblingDB("shop");

// ── customers: BSON types, Unicode edge cases, nested docs, arrays, null vs omitted ──
if (shopDb.customers.countDocuments() === 0) {
  shopDb.customers.insertMany([
    {
      _id: ObjectId("650000000000000000000001"),
      email: "hong@example.com",
      // Korean (NFC): Hong Gil-dong; nickname "Gil-dong"; Jongno-gu, Seoul; bio "Hello. I am a developer who likes databases."
      name: "\uD64D\uAE38\uB3D9",
      nickname: "\uAE38\uB3D9\uC774",
      address: {
        country: "KR",
        city: "\uC11C\uC6B8",
        street: "\uC11C\uC6B8\uD2B9\uBCC4\uC2DC \uC885\uB85C\uAD6C \uC138\uC885\uB300\uB85C 175",
        postal: "03172",
        geo: { lat: Double(37.5759), lng: Double(126.9768) },
      },
      tags: ["vip", "ko", "dev"],
      tier: "gold",
      is_active: true,
      login_count: Int32(42),
      loyalty_points: Long.fromString("9007199254740993"),
      balance: Decimal128("189000.50"),
      score: Double(98.75),
      avatar_bytes: BinData(0, "ZGF0YXJpZy1iaW4="),
      external_id: UUID("00112233-4455-6677-8899-aabbccddeeff"),
      code_pattern: /^vip-[a-z]+$/i,
      phone: "010-2024-1009",
      bio: "\uC548\uB155\uD558\uC138\uC694. \uB370\uC774\uD130\uBCA0\uC774\uC2A4\uB97C \uC88B\uC544\uD558\uB294 \uAC1C\uBC1C\uC790\uC785\uB2C8\uB2E4.",
      created_at: new Date("2024-09-10T00:00:00.000Z"),
    },
    {
      _id: ObjectId("650000000000000000000002"),
      email: "nfd@example.com",
      // Korean (NFD decomposed jamo): "Hangul NFD"; nickname compatibility jamo + emoji; bio describes NFD form.
      name: "\u1112\u1161\u11AB\u1100\u1173\u11AF NFD",
      nickname: "\u314B\u314B\u314B \uD83D\uDE02",
      address: {
        country: "KR",
        city: "\uBD80\uC0B0",
        street: "\uBD80\uC0B0\uAD11\uC5ED\uC2DC \uD574\uC6B4\uB300\uAD6C \uD574\uC6B4\uB300\uD574\uBCC0\uB85C 264",
      },
      tags: ["nfd", "unicode"],
      tier: "silver",
      is_active: true,
      login_count: Int32(7),
      loyalty_points: Long.fromString("0"),
      balance: Decimal128("12345678901234567890.1234567890"),
      score: Double(0.0),
      // Explicit nulls vs omitted keys (`avatar_bytes`, `external_id`, `code_pattern` omitted).
      phone: null,
      bio: "\uC774 \uD589\uC758 \uC774\uB984\uC740 NFD(\uC790\uBAA8 \uBD84\uD574) \uD615\uD0DC\uC785\uB2C8\uB2E4.",
      created_at: new Date("2024-12-13T07:17:18.000Z"),
    },
    {
      _id: ObjectId("650000000000000000000003"),
      email: "emoji@example.com",
      name: "Emoji \u30C6\u30B9\u30C8 \uD83D\uDC18",
      nickname: "\uD83D\uDC68\u200D\uD83D\uDC69\u200D\uD83D\uDC67\u200D\uD83D\uDC66 family",
      address: {
        country: "JP",
        city: "\u6C96\u7E04\u770C\u90A3\u8987\u5E02",
        street: "\u304A\u3082\u308D\u307E\u3061 242 \uD83C\uDFDD\uFE0F",
      },
      tags: ["\uD83D\uDD25", "\uD83D\uDE80", "\u2728"],
      tier: "platinum",
      is_active: true,
      login_count: Int32(128),
      loyalty_points: Long.fromString("-42"),
      balance: Decimal128("4500.00"),
      score: Double(4.99),
      avatar_bytes: BinData(0, ""),
      external_id: UUID("11111111-2222-3333-4444-555555555555"),
      phone: "+81-90-9999-8888",
      bio: "\u7D75\u6587\u5B57\u306E\u5E45\u30C6\u30B9\u30C8 \uD83C\uDDF0\uD83C\uDDF7\uD83C\uDDEF\uD83C\uDDF5\uD83C\uDDFA\uD83C\uDDF8 \u2705\u274C\u26A0\uFE0F",
      created_at: new Date("2024-04-05T03:34:56.000Z"),
    },
    {
      _id: ObjectId("650000000000000000000004"),
      email: "cjk@example.com",
      name: "\u9673\u5927\u6587 / \u5C71\u7530\u592A\u90CE / \u738B\u5C0F\u660E",
      nickname: null,
      address: {
        country: "TW",
        city: "\u81FA\u5317\u5E02",
        street: "\u4FE1\u7FA9\u8DEF\u4E94\u6BB57\u865F 10\u6A13",
      },
      tags: ["cjk", "zh-TW", "ja", "zh-CN"],
      tier: "bronze",
      is_active: false,
      login_count: Int32(3),
      loyalty_points: Long.fromString("1000"),
      balance: Decimal128("-0.01"),
      score: Double(72.5),
      code_pattern: /^cjk-\d{4}$/,
      bio: "\u4F60\u597D \u65E5\u672C\u8A9E \u4E2D\u6587\u6D4B\u8BD5 \u5168\u89D2\uFF21\uFF22\uFF23 \u534A\u89D2\uFF71\uFF72\uFF73",
      created_at: new Date("2024-01-02T00:00:00.000Z"),
    },
    {
      _id: ObjectId("650000000000000000000005"),
      email: "ascii@example.com",
      name: "Plain ASCII User",
      // `nickname`, `phone`, `bio`, `avatar_bytes`, `external_id`, `code_pattern` omitted intentionally.
      address: {
        country: "US",
        city: "Mountain View",
        street: "Tab\tinside address",
      },
      tags: [],
      tier: "bronze",
      is_active: true,
      login_count: Int32(1),
      loyalty_points: Long.fromString("1"),
      balance: Decimal128("0.00"),
      score: Double(100.0),
      created_at: new Date("2024-07-08T04:14:15.000Z"),
    },
    {
      _id: ObjectId("650000000000000000000006"),
      email: "multiline@example.com",
      name: "Multiline User",
      nickname: "e\u0301 combining",
      address: null,
      tags: ["multiline", "combining"],
      tier: "silver",
      is_active: false,
      login_count: Int32(15),
      loyalty_points: Long.fromString("500"),
      balance: Decimal128("99.95"),
      score: Double(-1.5),
      avatar_bytes: BinData(2, "AQIDBA=="),
      external_id: UUID("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
      code_pattern: /line\nbreak/m,
      phone: null,
      bio: "first line\nsecond line\nthird line",
      created_at: new Date("2024-08-09T07:17:18.000Z"),
    },
  ]);
}

shopDb.customers.createIndex({ email: 1 }, { unique: true, name: "ux_customers_email" });
shopDb.customers.createIndex(
  { is_active: 1, created_at: -1 },
  { name: "ix_customers_active_created" }
);
shopDb.customers.createIndex(
  { name: "text", bio: "text" },
  { name: "tx_customers_name_bio" }
);

// ── heterogeneous: disjoint/evolving schemas for drift, _extra, and sparse export ──
if (shopDb.heterogeneous.countDocuments() === 0) {
  shopDb.heterogeneous.insertMany([
    { _id: Int32(1), schema_ver: Int32(1), username: "alice", email: "alice@example.com", role: "admin" },
    { _id: Int32(2), schema_ver: Int32(2), account_id: "ACC-200", plan: "pro", seats: Int32(12), active: true },
    { _id: Int32(3), schema_ver: Int32(3), invoice: { id: "INV-9", total: Decimal128("250.00"), paid: true }, region: "ap-northeast-2" },
    { _id: Int32(4), schema_ver: Int32(4), sensor: "temp-01", metrics: [Double(21.5), Double(22.1), null], unit: "C" },
    { _id: Int32(5), flag_only: true },
    { _id: Int32(6), username: "bob", email: null, deprecated_field: "kept", nested_extra: { a: Int32(1), b: ["x", "y"] } },
  ]);
}

// ── events: 5,000 generated documents for paging, maxTimeMS, killOp, streaming export ──
if (shopDb.events.countDocuments() === 0) {
  const kinds = ["click", "view", "purchase", "error", "export"];
  const emails = [
    "hong@example.com",
    "nfd@example.com",
    "emoji@example.com",
    "cjk@example.com",
    "ascii@example.com",
  ];
  const baseMs = Date.parse("2025-01-01T00:00:00.000Z");
  // Far-future timestamp so the TTL index is present for introspection without expiring fixtures.
  const neverExpire = new Date("2099-01-01T00:00:00.000Z");
  const batchSize = 1000;
  for (let start = 0; start < 5000; start += batchSize) {
    const batch = [];
    for (let i = start; i < start + batchSize; i++) {
      batch.push({
        _id: Int32(i + 1),
        seq: Int32(i + 1),
        kind: kinds[i % kinds.length],
        customer_email: emails[i % emails.length],
        duration_ms: Int32((i * 37) % 10000),
        amount: Decimal128(((i * 17) % 50000 / 100).toFixed(2)),
        ok: i % 11 !== 0,
        payload: {
          page: Int32((i % 20) + 1),
          source: i % 2 === 0 ? "web" : "cli",
          // Korean: "event" for every 25th row
          note: i % 25 === 0 ? "\uC774\uBCA4\uD2B8 " + (i + 1) : null,
        },
        created_at: new Date(baseMs + i * 60000),
        expire_at: neverExpire,
      });
    }
    shopDb.events.insertMany(batch);
  }
}

shopDb.events.createIndex(
  { kind: 1, created_at: -1 },
  { name: "ix_events_kind_created" }
);
shopDb.events.createIndex(
  { expire_at: 1 },
  { expireAfterSeconds: 86400, name: "ttl_events_expire_at" }
);

// ── active_customers: MongoDB View over customers ──
if (shopDb.getCollectionInfos({ name: "active_customers" }).length === 0) {
  shopDb.createView("active_customers", "customers", [
    { $match: { is_active: true } },
    {
      $project: {
        email: 1,
        name: 1,
        "address.city": 1,
        tags: 1,
        tier: 1,
        created_at: 1,
      },
    },
  ]);
}

// ── validated_orders: collection with $jsonSchema validator for Structure introspection ──
if (shopDb.getCollectionInfos({ name: "validated_orders" }).length === 0) {
  shopDb.createCollection("validated_orders", {
    validationLevel: "strict",
    validationAction: "error",
    validator: {
      $jsonSchema: {
        bsonType: "object",
        required: ["order_no", "customer_email", "total", "status", "created_at"],
        properties: {
          order_no: {
            bsonType: "string",
            description: "Unique human-readable order identifier",
          },
          customer_email: {
            bsonType: "string",
            pattern: "^.+@.+\\..+$",
          },
          total: {
            bsonType: ["decimal", "double"],
            minimum: 0,
          },
          status: {
            enum: ["pending", "paid", "shipped", "cancelled"],
          },
          created_at: {
            bsonType: "date",
          },
        },
      },
    },
  });
}

shopDb.validated_orders.createIndex(
  { order_no: 1 },
  { unique: true, name: "ux_validated_orders_no" }
);

if (shopDb.validated_orders.countDocuments() === 0) {
  shopDb.validated_orders.insertMany([
    {
      _id: ObjectId("650100000000000000000001"),
      order_no: "ORD-2025-0001",
      customer_email: "hong@example.com",
      total: Decimal128("189000.00"),
      status: "paid",
      created_at: new Date("2025-01-10T09:00:00.000Z"),
    },
    {
      _id: ObjectId("650100000000000000000002"),
      order_no: "ORD-2025-0002",
      customer_email: "emoji@example.com",
      total: Decimal128("32900.00"),
      status: "pending",
      created_at: new Date("2025-01-11T10:30:00.000Z"),
    },
  ]);
}

// ── datarig DB: second authorized database for the `datarig` user ──
const appDb = db.getSiblingDB("datarig");
if (appDb.notes.countDocuments() === 0) {
  appDb.notes.insertMany([
    {
      _id: Int32(1),
      title: "Welcome",
      body: "Second authorized database for the datarig test user.",
      tags: ["meta"],
      created_at: new Date("2025-01-01T00:00:00.000Z"),
    },
    {
      _id: Int32(2),
      // Korean: "Test note"
      title: "\uD14C\uC2A4\uD2B8 \uBA54\uBAA8",
      body: "UTF-8 \uD55C\uAE00 check \u2705",
      tags: ["ko", "unicode"],
      created_at: new Date("2025-01-02T00:00:00.000Z"),
    },
  ]);
}
