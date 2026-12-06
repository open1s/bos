import ast
import json
import sys


def report_compile_error(result_path, error, preamble):
    line = error.lineno or 0
    column = error.offset or 0
    # The host prepends its own preamble to the program; a failure inside it is
    # the host's, not the caller's, and is reported without a line shift.
    in_program = line > preamble
    payload = {
        "where": "program" if in_program else "host",
        "line": line - preamble if in_program else line,
        "column": column,
        "message": error.msg,
        "text": (error.text or "").strip(),
    }
    with open(result_path, "w", encoding="utf-8") as result_file:
        json.dump({"compile_error": payload}, result_file, ensure_ascii=False)


def parse(source, code_path, result_path, preamble):
    # Typographic math (O(n²), x³) is valid in comments and strings but Python
    # identifiers cannot carry superscripts. If the parser rejected the
    # character, retry with the ASCII digit: the UTF-8 source stays the same
    # length and the line mapping is preserved.
    superscripts = str.maketrans({"⁰": "0", "¹": "1", "²": "2", "³": "3", "⁴": "4", "⁵": "5", "⁶": "6", "⁷": "7", "⁸": "8", "⁹": "9"})
    try:
        return ast.parse(source, filename=code_path, mode="exec")
    except SyntaxError as error:
        # A program that does not compile never ran: exit 4 tells the host to
        # report bad input rather than a tool failure.
        if "invalid character" not in str(error) or source == source.translate(superscripts):
            report_compile_error(result_path, error, preamble)
            sys.exit(4)
        try:
            return ast.parse(source.translate(superscripts), filename=code_path, mode="exec")
        except SyntaxError as retry:
            report_compile_error(result_path, retry, preamble)
            sys.exit(4)


def report_runtime_error(result_path, error, code_path, preamble):
    # The traceback's last frame in the caller's file is the failing statement;
    # its line is reported in the caller's own numbering, so the reader can fix
    # the line it wrote rather than a line of the generated file.
    line = 0
    trace = error.__traceback__
    while trace is not None:
        if trace.tb_frame.f_code.co_filename == code_path:
            line = trace.tb_lineno - preamble
        trace = trace.tb_next
    text = ""
    try:
        with open(code_path, encoding="utf-8") as source_file:
            rows = source_file.read().splitlines()
        if 0 < line + preamble <= len(rows):
            text = rows[line + preamble - 1].strip()
    except OSError:
        pass
    payload = {
        "type": type(error).__name__,
        "message": str(error),
        "line": max(line, 0),
        "text": text,
    }
    with open(result_path, "w", encoding="utf-8") as result_file:
        json.dump({"runtime_error": payload}, result_file, ensure_ascii=False)


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    code_path, result_path = sys.argv[1], sys.argv[2]
    # The host prepends this many lines to the program; a parse error is
    # reported against the caller's own numbering, not the generated file's.
    preamble = int(sys.argv[3]) if len(sys.argv) > 3 else 0
    with open(code_path, encoding="utf-8-sig") as source_file:
        source = source_file.read()
    tree = parse(source, code_path, result_path, preamble)
    namespace = {"__name__": "__main__", "__file__": code_path}
    has_result = bool(tree.body) and isinstance(tree.body[-1], ast.Expr)
    try:
        if has_result:
            prefix = ast.Module(body=tree.body[:-1], type_ignores=[])
            ast.fix_missing_locations(prefix)
            exec(compile(prefix, code_path, "exec"), namespace)
            expression = ast.Expression(tree.body[-1].value)
            ast.fix_missing_locations(expression)
            value = eval(compile(expression, code_path, "eval"), namespace)
        else:
            exec(compile(tree, code_path, "exec"), namespace)
            value = None
    except Exception as error:
        # A program that raises is a correction, not a tool failure: exit 5 with
        # the type, message and the caller's own line so the host can say what
        # to fix. SystemExit and KeyboardInterrupt keep their own behavior.
        report_runtime_error(result_path, error, code_path, preamble)
        sys.exit(5)
    # A print/expression call returning None is not a completion value. Keep
    # the key absent instead of rendering a literal null after the logs.
    if has_result and value is None:
        has_result = False
    try:
        json.dumps(value, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError) as error:
        print(f"run_code result is not lossless JSON: {error}", file=sys.stderr)
        sys.exit(3)
    with open(result_path, "w", encoding="utf-8") as result_file:
        json.dump({"has_result": has_result, "value": value}, result_file, ensure_ascii=False)


if __name__ == "__main__":
    main()
