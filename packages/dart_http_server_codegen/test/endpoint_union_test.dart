import 'dart:io';
import 'dart:isolate';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:dart_http_server_codegen/dart_http_server_codegen.dart';
import 'package:json_schema/json_schema.dart';
import 'package:test/test.dart';

void main() {
  test('nested writer compiles and a new endpoint case breaks an exhaustive consumer', () async {
    const child = JsonSchema.object(
      id: 'Child',
      properties: {'name': JsonSchema.string()},
      required: ['name'],
      additionalProperties: false,
    );
    const parent = JsonSchema.object(
      id: 'Parent',
      properties: {
        'children': JsonSchema.array(items: JsonSchema.componentRef('Child')),
        'rows': JsonSchema.array(
          items: JsonSchema.array(items: JsonSchema.integer(nullable: true)),
        ),
      },
      required: ['children'],
      additionalProperties: false,
    );
    final dir = await Directory.systemTemp.createTemp('http_union_');
    addTearDown(() => dir.delete(recursive: true));
    final config = await Isolate.packageConfig;
    Future<ProcessResult> compile(bool extra, {bool shared = true}) async {
      final spec = DartHttpClientLibrarySpec(
        className: 'Client',
        useSharedOperations: shared,
        exhaustiveErrors: true,
        directJsonBodyTypes: const {'Parent'},
        schemas: const [parent, child],
        operations: [
          for (final name in ['load', 'save'])
            DartHttpClientOperation(
              method: HttpMethod.post,
              path: '/$name',
              successType: 'String',
              bodyType: 'Parent',
              options: RouteOptions(
                operationId: name,
                body: const RequestBody.json(schema: JsonSchema.componentRef('Parent')),
                success: const ResponseSpec.text(),
                errors: [
                  const ErrorResponse(status: 404, code: 'Gone'),
                  if (name == 'save') const ErrorResponse(status: 409),
                  if (extra && name == 'load') const ErrorResponse(status: 403, code: 'Denied'),
                ],
              ),
            ),
        ],
      );
      final source = const DartHttpClientGenerator().generate(spec);
      expect(source, contains('DartHttpJsonByteWriter()'));
      expect(source, isNot(contains('out.value(v2.toJson())')));
      expect('class GoneHttpError'.allMatches(source), hasLength(1));
      await File('${dir.path}/client.dart').writeAsString(source);
      await File('${dir.path}/main.dart').writeAsString("""
import 'client.dart';
Future<int> handle(Client client, Parent body) async {
  final response = await client.load(body:body);
  final LoadError? started = (await client.load.start(body:body).future).error;
  return switch(response.error){
  null=>started?.status ?? 0,
  GoneHttpError()=>1,
  UnexpectedLoadError()=>2,
};
}
void main() {}
""");
      return Process.run(Platform.resolvedExecutable, [
        if (config != null) '--packages=${config.toFilePath()}',
        '${dir.path}/main.dart',
      ]);
    }

    final ok = await compile(false);
    expect(ok.exitCode, 0, reason: ok.stderr.toString());
    final custom = await compile(false, shared: false);
    expect(custom.exitCode, 0, reason: custom.stderr.toString());
    final broken = await compile(true);
    expect(broken.exitCode, isNot(0));
    expect(broken.stderr, contains('DeniedHttpError'));
    expect(broken.stderr, contains('exhaustiv'));
  }, timeout: const Timeout(Duration(minutes: 2)));
}
