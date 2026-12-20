import 'dart:io';
import 'dart:isolate';

import 'package:dart_http_server_codegen/dart_http_server_codegen.dart';
import 'package:json_schema/json_schema.dart';
import 'package:test/test.dart';

const _conflict = JsonSchema.object(
  id: 'ConflictDetails',
  properties: {
    'code': .string(),
    'current': .object(nullable: true, additionalProperties: true),
    'retry_after': .integer(),
  },
  required: ['code', 'current'],
);

const _spec = DartHttpClientLibrarySpec(
  className: 'Client',
  schemas: [_conflict],
  operations: [
    .new(
      method: .post,
      path: '/save',
      successType: 'bool',
      options: .new(
        operationId: 'save',
        success: .json(schema: .boolean()),
        errors: [
          .new(status: 409, code: 'EDIT_CONFLICT', schema: _conflict),
          .new(status: 429),
        ],
      ),
    ),
    .new(
      method: .get,
      path: '/load',
      successType: 'String',
      options: .new(
        operationId: 'load',
        success: .text(),
        errors: [.new(status: 403, code: 'NOT_ALLOWED')],
      ),
    ),
  ],
);

void main() {
  test('default output includes endpoint results and exhaustive client errors', () async {
    final dir = await Directory.systemTemp.createTemp('server_results_');
    addTearDown(() => dir.delete(recursive: true));
    await const DartHttpClientFileEmitter().emit(_spec, output: dir);
    final bindings = await File('${dir.path}/client.bindings.g.dart').readAsString();
    expect(bindings, contains('sealed class SaveError'));
    final results = await File('${dir.path}/server.results.g.dart').readAsString();
    expect(results, contains('const SaveResult.success(bool super.value) : super._();'));
    expect(results, contains('const LoadResult.success(String super.value) : super._();'));
    final config = await Isolate.packageConfig;
    Future<ProcessResult> run(String code) async {
      final main = File('${dir.path}/main.dart');
      await main.writeAsString("""
import 'package:dart_http_core/dart_http_core.dart';
import 'server.results.g.dart';

SaveResult save() => .editConflict(current: null);
LoadResult load() => const .notAllowed();
void main() {
  $code
}
""");
      return Process.run(Platform.resolvedExecutable, [
        if (config != null) '--packages=${config.toFilePath()}',
        main.path,
      ]);
    }

    final ok = await run("""
      final saved = save().toResponse(errorHeaders: const [HttpHeader('cache-control','no-store')]) as RawResponse;
      final denied = load().toResponse() as RawResponse;
      final rate = const SaveResult.httpStatus429().toResponse() as RawResponse;
      final success = const SaveResult.success(true);
      final retry = SaveResult.editConflict(current: {'id': 42}, retryAfter: 3).toResponse() as RawResponse;
      print([saved.status, saved.body, saved.headers.single.value, denied.status, denied.body,
        rate.status, rate.body, success.isError, success.toResponse(), retry.body]);
    """);
    expect(ok.exitCode, 0, reason: '${ok.stderr}');
    expect(
      ok.stdout.toString().trim(),
      '[409, {code: EDIT_CONFLICT, current: null}, no-store, 403, {code: NOT_ALLOWED}, '
      '429, {}, false, true, {code: EDIT_CONFLICT, current: {id: 42}, retry_after: 3}]',
    );
    final bad = await run("""
      SaveResult wrong = load();
      SaveResult.notAllowed();
      SaveResult.success(1);
      SaveResult.editConflict();
      SaveResult.editConflict(current: 'invalid');
      SaveResult.editConflict(current: null, code: 'changed');
    """);
    expect(bad.exitCode, isNot(0));
    for (final needle in ['LoadResult', 'notAllowed', 'bool', 'current', 'Map', 'code']) {
      expect(bad.stderr, contains(needle));
    }
  }, timeout: const Timeout(Duration(minutes: 2)));

  test('legacy output is available explicitly', () {
    final source = const DartHttpClientGenerator().generate(
      const DartHttpClientLibrarySpec(
        className: 'Client',
        exhaustiveErrors: false,
        operations: [
          .new(
            method: .get,
            path: '/read',
            successType: 'String',
            options: .new(operationId: 'read', success: .text(), errors: [.new(status: 404)]),
          ),
        ],
      ),
    );
    expect(source, isNot(contains('ReadResult')));
    expect(source, isNot(contains('sealed class ReadError')));
  });
}
