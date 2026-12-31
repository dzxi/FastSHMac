    #[test]
    fn extract_decl_names_matches_ts_const_arrow_and_rust_const_items() {
        assert_eq!(
            extract_decl_names("ts", "export const fun = (x: number): number => {"),
            vec!["fun".to_string()]
        );
        assert_eq!(
            extract_decl_names("ts", "export const myHandler: Handler = (req) => {"),
            vec!["myHandler".to_string()]
        );
        assert_eq!(
            extract_decl_names("rs", "pub const fn helper() -> usize {"),
            vec!["helper".to_string()]
        );
        assert_eq!(
            extract_decl_names("rs", "pub const MAX_ITEMS: usize = 64;"),
            vec!["MAX_ITEMS".to_string()]
        );
        assert_eq!(
            extract_decl_names("rs", "pub static mut STATE: usize = 0;"),
            vec!["STATE".to_string()]
        );
        assert_eq!(
            extract_decl_names("kt", "suspend fun <T> fetch(id: T): T {"),
            vec!["fetch".to_string()]
        );
    }
    #[test]
    fn slice_symbol_finds_members_and_qualified_names_in_six_languages() {
        check_symbols(
            "rs",
            r####"pub struct Store<T> {
    items: Vec<T>,
}

impl<T: Clone> Store<T> {
    pub(crate) async fn load_all(&self) -> Vec<T>
    where
        T: Send,
    {
        self.items.clone()
    }
    pub const fn len_hint() -> usize {
        0
    }
}

impl std::fmt::Display for Store<u8> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{{")
    }
}
"####,
            &[
                ("Store", &[(1, 3), (5, 15), (17, 21)]),
                ("load_all", &[(6, 11)]),
                ("len_hint", &[(12, 14)]),
                ("fmt", &[(18, 20)]),
                ("Store::load_all", &[(6, 11)]),
            ],
        );
        check_symbols(
            "py",
            r####"import os

@dataclass
class Loader:
    def load(self, path: str,
             mode: str = "r") -> str:
        """Doc {
        """
        return path

    async def load_many(self):
        return []

def main():
    pass
"####,
            &[
                ("Loader", &[(4, 12)]),
                ("Loader.load", &[(5, 9)]),
                ("Loader.load_many", &[(11, 12)]),
                ("main", &[(14, 15)]),
            ],
        );
        check_symbols(
            "ts",
            r####"export interface Options {
  name: string;
}
export const handler = async (req: Request): Promise<Response> => {
  return new Response(`hi ${req.url} }`);
};
export default class Server<T> {
  private count = 0;
  static create(): Server<void> {
    return new Server();
  }
  async start(port: number) {
    const re = /[}]/;
    return re;
  }
}
export function useThing<T>(x: T): T {
  return x;
}
"####,
            &[
                ("Options", &[(1, 3)]),
                ("handler", &[(4, 6)]),
                ("Server", &[(7, 16)]),
                ("create", &[(9, 11)]),
                ("start", &[(12, 15)]),
                ("Server.start", &[(12, 15)]),
                ("useThing", &[(17, 19)]),
            ],
        );
        check_symbols(
            "go",
            r####"package main

type Server struct {
	name string
}

func (s *Server) Start() error {
	fmt.Println("}")
	return nil
}

func Map[T any](x []T) []T {
	return x
}
"####,
            &[
                ("Server", &[(3, 5)]),
                ("Start", &[(7, 10)]),
                ("Server.Start", &[(7, 10)]),
                ("Map", &[(12, 14)]),
            ],
        );
        check_symbols(
            "cs",
            r####"namespace App;

public sealed class Engine
{
    public Engine(string name)
    {
        Name = name;
    }

    public string Name { get; }

    public async Task<List<int>> RunAsync(
        int count,
        CancellationToken ct = default)
    {
        var s = @"}";
        return new();
    }

    public int Twice(int x) => x * 2;
}
"####,
            &[
                ("Engine", &[(3, 21)]),
                ("RunAsync", &[(12, 18)]),
                ("Name", &[(10, 10)]),
                ("Twice", &[(20, 20)]),
                ("Engine.RunAsync", &[(12, 18)]),
            ],
        );
        check_symbols(
            "cpp",
            r####"#include <vector>
namespace ns {
class Widget {
 public:
  Widget();
  int area() const;
};

Widget::Widget() {
}

int Widget::area() const {
  return 1;
}

template <typename T>
T clamp(T v, T lo, T hi)
{
  return v;
}

static const char* name_of(int id) {
  return "}";
}
}
"####,
            &[
                ("Widget", &[(3, 7), (9, 10)]),
                ("area", &[(12, 14)]),
                ("clamp", &[(17, 20)]),
                ("name_of", &[(22, 24)]),
                ("Widget::area", &[(6, 6), (12, 14)]),
            ],
        );
    }

    fn check_symbols(ext: &str, source: &str, cases: &[(&str, &[(usize, usize)])]) {
        let lines: Vec<&str> = source.lines().collect();
        for (symbol, expected) in cases {
            assert_eq!(
                super::resolve_symbol_spans(ext, &lines, symbol),
                *expected,
                "{ext} {symbol}"
            );
        }
    }

    #[test]
    fn slice_missing_symbol_lists_nearest_names_with_ranges() {
        let lines = ["impl Store {", "    fn load_all(&self) {", "    }", "}"];
        assert_eq!(
            super::missing_symbol_message("a.rs", "rs", &lines, "loadall"),
            "slice: symbol 'loadall' not found in 'a.rs'; nearest: load_all L2-L3\n"
        );
        assert_eq!(
            super::missing_symbol_message("a.rs", "rs", &lines, "zzz"),
            "slice: symbol 'zzz' not found in 'a.rs'; declared here: Store L1-L4, load_all L2-L3\n"
        );
    }

    #[test]
    fn slice_brace_span_skips_braces_that_do_not_close_the_body() {
        let multiline = ["fn a() {", "    let s = \"", "}", "\";", "    let r = r#\"}\"#;", "}"];
        check_symbols("rs", &multiline.join("\n"), &[("a", &[(1, 6)])]);
        let cs = "class A\n{\n    string S()\n    {\n        return @\"\n}\n\";\n    }\n}\n";
        check_symbols("cs", cs, &[("S", &[(3, 8)]), ("A", &[(1, 9)])]);
        let go = "func f() {\n\ts := `\n}\n`\n}\n";
        check_symbols("go", go, &[("f", &[(1, 5)])]);
        let ts = "function f({ a }: { a: string }) {\n  return `x ${a ? '}' : `{`} y`;\n}\nconst g = wrap(() => {\n  return 1;\n})\nconst h = 1;\n";
        check_symbols("ts", ts, &[("f", &[(1, 3)]), ("g", &[(4, 6)])]);
    }
