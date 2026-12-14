## 0.1.3

- Use shared media type matching for upload requests.

## 0.1.2

- Report a server offset behind the confirmed checkpoint and one beyond the
  upload length as separate errors instead of "exceeds upload length".
- Require `dart_http_core` 0.4.0.

## 0.1.1

- Recover interrupted transfers and completion results, distinguish transport progress from confirmed offsets, add the router extension and persistent filesystem upload store.

## 0.1.0

- Add careful-creation resumable upload clients, server routes, durable
  checkpoints, retry recovery, storage contracts, and an in-memory reference
  store for draft interoperability version 9.
- Stream server-side appends through Native Exchange and expose native upload
  content to storage implementations without a Dart payload copy.
