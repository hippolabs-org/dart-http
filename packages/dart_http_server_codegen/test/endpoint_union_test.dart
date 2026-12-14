import 'dart:io';
import 'dart:isolate';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:dart_http_server_codegen/dart_http_server_codegen.dart';
import 'package:json_schema/json_schema.dart';
import 'package:test/test.dart';

void main() {
  test('body bindings select imported constants by operation ID', () {
    DartHttpClientLibrarySpec spec(String id, DartHttpBodyBinding binding) =>
        DartHttpClientLibrarySpec(
          className: 'Client',
          bodyBindings: {id: binding},
          operations: [
            DartHttpClientOperation(
              method: HttpMethod.post,
              path: '/convert',
              successType: 'String',
              bodyType: 'String',
              options: const RouteOptions(
                operationId: 'convert',
                body: RequestBody.json(schema: JsonSchema.string()),
                success: ResponseSpec.json(schema: JsonSchema.string()),
              ),
            ),
          ],
        );
    const generator = DartHttpClientGenerator();
    const both = DartHttpBodyBinding(encoder: 'Codecs.input', decoder: 'output');
    final source = generator.generate(spec('convert', both));
    expect(source, contains('bodyEncoder: Codecs.input'));
    expect(source, contains('bodyDecoder: output'));
    expect(
      generator.generate(spec('convert', const DartHttpBodyBinding(encoder: 'custom'))),
      contains('JsonBodyDecoder<String>'),
    );
    expect(() => generator.generate(spec('missing', both)), throwsArgumentError);
    expect(
      () => generator.generate(spec('convert', const DartHttpBodyBinding(encoder: 'make()'))),
      throwsArgumentError,
    );
  });

  test('shares ordered lists without merging endpoint types or changing wire codes', () {
    const gone = ErrorResponse(status: 404, code: 'AGENT_NOT_FOUND');
    const denied = ErrorResponse(status: 403, code: 'AccessDenied');
    String generate(ErrorResponse last) => const DartHttpClientGenerator().generate(
      DartHttpClientLibrarySpec(
        className: 'Client',
        exhaustiveErrors: true,
        operations: [
          for (final name in ['load', 'save', 'remove'])
            DartHttpClientOperation(
              method: HttpMethod.get,
              path: '/$name',
              successType: 'String',
              options: RouteOptions(
                operationId: name,
                success: const ResponseSpec.text(),
                errors: name == 'remove' ? [denied, last] : [gone, denied],
              ),
            ),
        ],
      ),
    );
    final source = generate(gone);
    expect('const _httpErrors'.allMatches(source), hasLength(1));
    expect('errors: _httpErrors0'.allMatches(source), hasLength(2));
    expect(source, contains('class AgentNotFoundHttpError'));
    expect(source, contains("code: 'AGENT_NOT_FOUND'"));
    expect(source, contains('class AccessDeniedHttpError'));
    expect(source, contains('sealed class LoadError'));
    expect(source, contains('sealed class SaveError'));
    expect(source, contains('extends DartHttpUnexpectedError'));
    expect(
      () => generate(const ErrorResponse(status: 404, code: 'AgentNotFound')),
      throwsStateError,
    );
  });

  test('JSON codec compiles and a new endpoint case breaks an exhaustive consumer', () async {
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
      expect(source, contains('JsonBodyEncoder<Parent>'));
      expect(source, isNot(contains('encodeJsonBytes')));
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
