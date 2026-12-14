part of 'dart_http_client_generator.dart';

/// Emit direct field reads only for models whose generated representation is
/// known. Handwritten and recursive references keep their own toJson boundary.
final class _JsonBodyWriters {
  _JsonBodyWriters(this.spec, this.declarations);
  final DartHttpClientLibrarySpec spec;
  final List<Spec> declarations;
  final _names = <String, String>{};
  final _shapes = <String, String>{};
  late final _objects = <String, JsonObjectSchema>{
    for (final schema in spec.schemas.whereType<JsonObjectSchema>()) ?schema.id: schema,
  };

  Expression? writer(String type, RequestBody body) {
    final schema = body.schema is JsonReferenceSchema
        ? _objects[jsonSchemaRouteId(body.schema)]
        : body.schema;
    if (!spec.directJsonBodyTypes.contains(type) ||
        schema is! JsonObjectSchema ||
        !_eligible(schema) ||
        schema.nullable ||
        body.contentType.split(';').first.trim().toLowerCase() != 'application/json') {
      return null;
    }
    final shape = jsonEncode(schema.toJson());
    if (_shapes.putIfAbsent(type, () => shape) != shape) {
      throw StateError('Incompatible JSON body schemas for $type');
    }
    if (schema.properties.isEmpty) return refer('encodeEmptyJsonObject');
    return refer(
      _names.putIfAbsent(type, () {
        final name = '_writeJson${_names.length}';
        final fields = schema.properties;
        if (fields.length == 1) {
          final key = fields.keys.single;
          final field = fields[key];
          if (schema.required.contains(key) &&
              field is JsonStringSchema &&
              !field.nullable &&
              field.dartType == null &&
              field.format == null &&
              field.enumValues.isEmpty) {
            final prefix = utf8.encode('{${jsonEncode(key)}:"');
            declarations.add(
              Code(
                "List<int> $name($type value) => encodeJsonStringField(const <int>$prefix, '$key', value.${schemaModelFieldName(key)});",
              ),
            );
            return name;
          }
        }
        final code = StringBuffer(
          'List<int> $name($type value) { final out = DartHttpJsonByteWriter();',
        );
        _object(code, schema, 'value', 0, {type});
        declarations.add(Code('$code return out.finish(); }'));
        return name;
      }),
    );
  }

  static final _identifier = RegExp(r'^[a-z][a-zA-Z0-9_]*$');
  bool _eligible(JsonObjectSchema schema) =>
      schema.additionalProperties == false && schema.properties.keys.every(_identifier.hasMatch);

  void _object(
    StringBuffer code,
    JsonObjectSchema schema,
    String value,
    int depth,
    Set<String> path,
  ) {
    var first = true;
    for (final field in schema.properties.entries) {
      final prefix = '${first ? '{' : ','}"${field.key}":';
      code.writeln("out.ascii('$prefix');");
      first = false;
      _field(
        code,
        field.value,
        '$value.${schemaModelFieldName(field.key)}',
        depth + 1,
        path,
        nullable: !schema.required.contains(field.key) || field.value.nullable,
      );
    }
    if (first) code.writeln('out.byte(123);');
    code.writeln('out.byte(125);');
  }

  void _field(
    StringBuffer code,
    JsonSchema schema,
    String source,
    int depth,
    Set<String> path, {
    required bool nullable,
  }) {
    final local = 'v$depth';
    code.writeln('{ final $local = $source;');
    if (nullable) code.writeln("if ($local == null) {out.ascii('null');} else {");
    if (schema case JsonArraySchema(:final items?)) {
      code.writeln(
        'out.byte(91); var first$depth=true; for (final item$depth in $local) { if (!first$depth) out.byte(44); first$depth=false;',
      );
      _field(code, items, 'item$depth', depth + 1, path, nullable: items.nullable);
      code.writeln('} out.byte(93);');
    } else {
      final id = _clientSchemaTypeId(schema);
      final model = _schemaTypeFromId(id, spec.schemaTypes);
      final nested = schema is JsonObjectSchema
          ? schema
          : schema is JsonReferenceSchema
          ? _objects[id]
          : null;
      if (nested != null &&
          model != null &&
          !path.contains(model) &&
          _eligible(nested) &&
          (spec.directJsonBodyTypes.contains(model) ||
              (!spec.externalSchemaIds.contains(id) && !spec.schemaTypes.containsKey(id)))) {
        _object(code, nested, local, depth, {...path, model});
      } else {
        final encoded = _encodeSchemaValue(
          schema,
          local,
          nullable: false,
          schemaTypes: spec.schemaTypes,
        );
        code.writeln('out.value($encoded);');
      }
    }
    if (nullable) code.writeln('}');
    code.writeln('}');
  }
}
