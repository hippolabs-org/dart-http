import 'package:dart_http_core/dart_http_core.dart';

const specs = [
  DartHttpClientErrorSpec(status: 403, code: 'Denied'),
  DartHttpClientErrorSpec(status: 404, code: 'Missing'),
  DartHttpClientErrorSpec(status: 409, code: 'Conflict'),
  DartHttpClientErrorSpec(status: 409, code: 'Locked'),
];

@pragma('vm:never-inline')
DartHttpClientErrorSpec? scan(int status, String code) {
  for (final spec in specs) {
    if (spec.status == status && spec.code == code) return spec;
  }
  return null;
}

@pragma('vm:never-inline')
DartHttpClientErrorSpec? dispatch(int status, String code) => switch ((status, code)) {
  (403, 'Denied') => specs[0],
  (404, 'Missing') => specs[1],
  (409, 'Conflict') => specs[2],
  (409, 'Locked') => specs[3],
  _ => null,
};

final class _Transport implements HttpClientTransport {
  int index = 0;
  static const replies = [
    DartHttpClientResponse(status: 403, contentType: 'application/json', body: '{"code":"Denied"}'),
    DartHttpClientResponse(
      status: 404,
      contentType: 'application/json',
      body: '{"code":"Missing"}',
    ),
    DartHttpClientResponse(
      status: 409,
      contentType: 'application/json',
      body: '{"code":"Conflict"}',
    ),
    DartHttpClientResponse(status: 409, contentType: 'application/json', body: '{"code":"Locked"}'),
    DartHttpClientResponse(status: 409, contentType: 'application/json', body: '{"code":"Future"}'),
    DartHttpClientResponse(
      status: 500,
      contentType: 'application/json',
      body: '{"code":"Missing"}',
    ),
  ];
  @override
  Future<DartHttpClientResponse> send(DartHttpClientRequest request) async =>
      replies[index++ % replies.length];
  @override
  Future<DartHttpClientStreamedResponse> sendStream(DartHttpClientRequest request) =>
      throw UnsupportedError('buffered only');
}

final class _Client extends DartHttpClientBase {
  _Client() : super(baseUri: Uri.parse('https://example.test'), transport: _Transport());
}

Future<void> main() async {
  final client = _Client();
  const request = DartHttpClientInvocation<Object?, Never, Never, Never, Never>(
    method: HttpMethod.get,
    pathTemplate: '/test',
    success: DartHttpClientResponseSpec<Object?>(status: 200, contentType: 'application/json'),
    errors: specs,
  );
  final codes = ['Denied', 'Missing', 'Conflict', 'Locked', 'Future', 'Missing'];
  final samples = <String, List<double>>{};
  for (var round = 0; round < 8; round++) {
    for (final lookup in round.isEven ? [scan, dispatch] : [dispatch, scan]) {
      var hits = 0;
      final sw = Stopwatch()..start();
      for (var i = 0; i < 6000000; i++) {
        final j = i % 6;
        if (lookup(_Transport.replies[j].status, codes[j]) != null) hits++;
      }
      sw.stop();
      if (hits != 4000000) throw StateError('lookup mismatch');
      if (round > 0) {
        (samples[lookup == scan ? 'scan' : 'switch'] ??= []).add(sw.elapsedMicroseconds / 6000);
      }
    }
    var hits = 0;
    final sw = Stopwatch()..start();
    for (var i = 0; i < 60000; i++) {
      if ((await client.invoke(request)).error!.code != null) hits++;
    }
    sw.stop();
    if (hits != 40000) throw StateError('decode mismatch');
    if (round > 0) (samples['buffered'] ??= []).add(sw.elapsedMicroseconds / 60);
  }
  for (final entry in samples.entries) {
    entry.value.sort();
    print('${entry.key} ${entry.value[3]} ns/op');
  }
}
