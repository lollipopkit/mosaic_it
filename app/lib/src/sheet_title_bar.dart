import 'package:material_ui/material_ui.dart';

/// Sheet title row with an explicit close button outside the header semantics.
///
/// Pass to `SheetScaffold`'s `header` slot (with `title: null` and
/// `headerPadding: SheetTitleBar.padding`) so the close button is not merged
/// into `Semantics(header: true, namesRoute: true)`.
class SheetTitleBar extends StatelessWidget {
  const SheetTitleBar(this.title, {super.key, this.below});

  final String title;

  /// Optional secondary widget rendered below the title row, aligned with the
  /// sheet's standard 17px horizontal inset.
  final Widget? below;

  static const padding = EdgeInsetsDirectional.fromSTEB(17, 0, 7, 3);

  @override
  Widget build(BuildContext context) {
    final row = Row(
      children: [
        Expanded(
          child: Semantics(
            header: true,
            namesRoute: true,
            child: Text(title, style: Theme.of(context).textTheme.titleMedium),
          ),
        ),
        IconButton(
          visualDensity: VisualDensity.compact,
          icon: const Icon(Icons.close),
          tooltip: MaterialLocalizations.of(context).closeButtonTooltip,
          onPressed: () => Navigator.of(context).pop(),
        ),
      ],
    );
    if (below case final extra?) {
      return Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          row,
          Padding(
            padding: const EdgeInsetsDirectional.only(end: 10, top: 4),
            child: extra,
          ),
        ],
      );
    }
    return row;
  }
}
