import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:typed_data';

import 'package:dart_http_protobuf/dart_http_protobuf.dart';
import 'package:dart_http_server_codegen/dart_http_server_codegen.dart';
import 'package:dart_http_server_runtime/dart_http_server_runtime.dart';
import 'package:protobuf/well_known_types/google/protobuf/wrappers.pb.dart';
import 'package:test/test.dart';

const _codec = ProtobufBodyCodec<StringValue>(StringValue.fromBuffer);
const _endpoint = ProtobufEndpoint<StringValue, StringValue>(
  input: _codec,
  output: _codec,
  maxBytes: 512,
);

void main() {
  test('preserves empty messages, rejects malformed or oversized data', () {
    expect(_endpoint.read(null), StringValue());
    // An older reader accepts an additional varint field (tag 2).
    expect(_endpoint.read(Uint8List.fromList([10, 1, 65, 16, 1])).value, 'A');
    expect(
      () => _endpoint.read(Uint8List.fromList([10, 5, 65])),
      throwsA(same(ProtobufEndpoint.invalid)),
    );
    expect(() => _endpoint.read(Uint8List(513)), throwsA(same(ProtobufEndpoint.tooLarge)));
    final mapped = MappedProtobufCodec<String, StringValue>(
      message: _codec,
      toMessage: (s) => StringValue(value: s),
      fromMessage: (m) => m.value,
    );
    expect(mapped.decode(mapped.encode('🎧')), '🎧');
  });

  test(
    'generated typed client and real HTTP server exchange binary success and JSON errors',
    () async {
      final app = DartHttp<void>();
      app.post(
        '/echo',
        options: RouteOptions(
          operationId: 'echo',
          body: _endpoint.body,
          success: _endpoint.success,
          errors: const [ProtobufEndpoint.invalid, ProtobufEndpoint.tooLarge],
        ),
        handler: (ctx) {
          final message = _endpoint.read(ctx.req.bodyOrNull);
          if (message.value == 'reject') throw ProtobufEndpoint.invalid;
          if (message.value == 'wrong') return RawResponse.json(status: 200, body: {});
          return _endpoint.respond(message);
        },
      );
      final server = await app.listen(port: 0);
      addTearDown(server.close);
      final spec = DartHttpClientLibrarySpec.fromRouter(
        className: 'EchoClient',
        router: app,
        additionalImports: const ['codec.dart'],
        options: const DartHttpClientGenerationOptions(
          exhaustiveErrors: true,
          bodyBindings: {
            'echo': DartHttpBodyBinding(
              encoder: 'codec',
              decoder: 'codec',
              bodyType: 'StringValue',
              successType: 'StringValue',
            ),
          },
        ),
      );
      final dir = await Directory.systemTemp.createTemp('pb_client_');
      addTearDown(() => dir.delete(recursive: true));
      await File('${dir.path}/client.dart')
          .writeAsString(const DartHttpClientGenerator().generate(spec));
      await File('${dir.path}/codec.dart').writeAsString("""
import 'package:dart_http_protobuf/dart_http_protobuf.dart';
import 'package:protobuf/well_known_types/google/protobuf/wrappers.pb.dart';
export 'package:protobuf/well_known_types/google/protobuf/wrappers.pb.dart';
const codec = ProtobufBodyCodec<StringValue>(StringValue.fromBuffer);
""");
      await File('${dir.path}/main.dart').writeAsString("""
import 'package:dart_http_client/dart_http_client.dart';
import 'package:dart_http_core/dart_http_core.dart';
import 'client.dart';
import 'codec.dart';
Future<void> main() async {
  final transport = DartHttpClientTransport();
  try {
    final client = EchoClient(baseUri: Uri.parse('http://127.0.0.1:${server.port}'), transport: transport);
    for(final value in ['hello 🎧', '']) {
      final response = await client.echo(body: StringValue(value:value));
      if (response.requireData.value != value) throw StateError('echo');
    }
    final EchoError? error = (await client.echo(body:StringValue(value:'reject'))).error;
    if (error is! InvalidProtobufHttpError) throw StateError('error mapping');
    try {
      await client.echo(body:StringValue(value:'wrong'));
      throw StateError('wrong content type');
    } on DartHttpDecodingException { }
  } finally { transport.close(); }
}
""");
      final config = await Isolate.packageConfig;
      final run = await Process.run(Platform.resolvedExecutable, [
        if (config != null) '--packages=${config.toFilePath()}',
        '${dir.path}/main.dart',
      ]);
      expect(run.exitCode, 0, reason: '${run.stdout}\n${run.stderr}');
      final http = HttpClient();
      addTearDown(() => http.close(force: true));
      Future<HttpClientResponse> post(String mime, List<int> bytes) async {
        final request = await http.post('127.0.0.1', server.port, '/echo');
        request.headers.set('content-type', mime);
        request.add(bytes);
        return request.close();
      }

      final wrong = await post('text/plain', [65]);
      expect(wrong.statusCode, 415);
      await wrong.drain<void>();
      final oversized = await post(protobufContentType, Uint8List(513));
      expect(oversized.statusCode, 413);
      await oversized.drain<void>();
      final response = await post(protobufContentType, [10, 5, 65]);
      expect(response.statusCode, 400);
      expect(jsonDecode(await utf8.decoder.bind(response).join()), {'code': 'InvalidProtobuf'});
    },
    timeout: const Timeout(Duration(minutes: 2)),
  );
}
