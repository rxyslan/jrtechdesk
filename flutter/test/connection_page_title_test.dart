import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/connection_page_title.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

const _title = 'Controle um Computador Remoto';

class _Binding extends Fake implements RustdeskImpl {
  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name == 'Control Remote Desktop' ? _title : name;
}

void main() {
  testWidgets('Portuguese title and help icon fit in the connection card',
      (tester) async {
    platformFFI.setBindingForTesting(_Binding());
    const cardKey = ValueKey('connection-card');
    await tester.pumpWidget(MaterialApp(
      home: Center(
        child: SizedBox(
          key: cardKey,
          width: 320,
          child: Builder(
            builder: (context) => getConnectionPageTitle(context, false),
          ),
        ),
      ),
    ));

    expect(tester.takeException(), isNull);
    expect(find.text(_title), findsOneWidget);
    expect(
      tester.getTopRight(find.byIcon(Icons.help_outline_outlined)).dx,
      lessThanOrEqualTo(tester.getTopRight(find.byKey(cardKey)).dx),
    );
  });
}
