//! How cl.exe and clang-cl read their `/EH` options.
//!
//! build.rs asks for `/EHs` for the system backend's shim, but cc puts
//! `CXXFLAGS` after the flags a build script adds, and both compilers also
//! read options from the `CL` variable (before the command line) and `_CL_`
//! (after it). So a `/EHsc` in any of those turns `c` back on, and the shim's
//! own `_CPPUNWIND` check cannot see it, since `c` defines no macro.

/// The exception handling an MSVC-style command line ends up with.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ExceptionModel {
    /// `s`: C++ exceptions, with unwinding.
    pub(crate) synchronous: bool,
    /// `a`: structured exceptions too, with unwinding.
    pub(crate) asynchronous: bool,
    /// `c`: functions declared `extern "C"` never throw. Only counts with `s`.
    pub(crate) extern_c_nothrow: bool,
}

impl ExceptionModel {
    /// Reads `args` left to right. Each `/EH` or `-EH` option sets the letters
    /// it names and clears those followed by `-`, and for each letter the last
    /// one wins, so `/EHs /EHsc` ends with `c` on and `/EHsc-` is `/EHs`.
    ///
    /// Where the two compilers differ, this takes whichever reading leaves
    /// `extern "C"` throws uncaught. cl.exe's documentation has `a` override
    /// `s` and `c`, but clang-cl lets a later `s` replace `a`, so this does
    /// too. clang-cl ignores `/GX` beside any `/EH` option, but cl.exe has it
    /// mean `/EHsc`, so this reads it as `/EHsc` where it stands, and `/GX-`
    /// as no exception handling at all.
    pub(crate) fn of_args<'a>(args: impl IntoIterator<Item = &'a str>) -> Self {
        let mut model = Self::default();
        for option in args.into_iter().filter_map(option_name) {
            if let Some(letters) = option.strip_prefix("EH") {
                let mut letters = letters.chars().peekable();
                while let Some(letter) = letters.next() {
                    let on = letters.next_if_eq(&'-').is_none();
                    match letter {
                        's' => {
                            model.synchronous = on;
                            model.asynchronous &= !on;
                        }
                        'a' => {
                            model.asynchronous = on;
                            model.synchronous &= !on;
                        }
                        'c' => model.extern_c_nothrow = on,
                        _ => {}
                    }
                }
            } else if option == "GX" {
                model = Self {
                    synchronous: true,
                    asynchronous: false,
                    extern_c_nothrow: true,
                };
            } else if option == "GX-" {
                model = Self::default();
            }
        }
        model
    }

    /// Reads a compiler run with `args` on its command line and the `CL` and
    /// `_CL_` variables as given, in the order the compiler does. Options in
    /// a variable are separated by spaces.
    pub(crate) fn of_run<'a>(
        cl: Option<&'a str>,
        args: impl IntoIterator<Item = &'a str>,
        cl_after: Option<&'a str>,
    ) -> Self {
        let before = cl.into_iter().flat_map(str::split_whitespace);
        let after = cl_after.into_iter().flat_map(str::split_whitespace);
        Self::of_args(before.chain(args).chain(after))
    }

    /// Whether `arg` is an option [`Self::of_args`] reads.
    pub(crate) fn is_exception_option(arg: &str) -> bool {
        option_name(arg)
            .is_some_and(|option| option.starts_with("EH") || option == "GX" || option == "GX-")
    }

    /// Whether code built this way unwinds a C++ exception and can catch one
    /// thrown out of an `extern "C"` function.
    pub(crate) fn catches_throws_from_c_functions(self) -> bool {
        self.asynchronous || (self.synchronous && !self.extern_c_nothrow)
    }
}

/// `arg` without its leading `/` or `-`.
fn option_name(arg: &str) -> Option<&str> {
    arg.strip_prefix('/').or_else(|| arg.strip_prefix('-'))
}

/// The expected values are what clang-cl 23's driver passes to its compiler
/// (`clang-cl -###`): `-fcxx-exceptions` without `-fexternc-nounwind`, or
/// with `-fasync-exceptions`, is a yes. The `/GX` cases follow cl.exe's
/// documentation instead, as [`ExceptionModel::of_args`] says.
#[cfg(test)]
mod tests {
    use super::ExceptionModel;

    fn catches(args: &[&str]) -> bool {
        ExceptionModel::of_args(args.iter().copied()).catches_throws_from_c_functions()
    }

    fn run_catches(cl: Option<&str>, args: &[&str], cl_after: Option<&str>) -> bool {
        ExceptionModel::of_run(cl, args.iter().copied(), cl_after).catches_throws_from_c_functions()
    }

    #[test]
    fn eh_s_alone_catches() {
        assert!(catches(&["-EHs"]));
        assert!(catches(&["-nologo", "-O1", "-EHs", "-DNDEBUG=1"]));
    }

    #[test]
    fn eh_sc_after_eh_s_turns_c_back_on() {
        // build.rs's flag, then a `CXXFLAGS` of /EHsc, in the order cc passes them.
        assert!(!catches(&["-EHs", "/EHsc"]));
        assert!(!catches(&["/EHsc"]));
        assert!(!catches(&["-EHs", "/EHc"]));
        // `c` stays on when a later option names only `s`.
        assert!(!catches(&["/EHsc", "-EHs"]));
    }

    #[test]
    fn a_trailing_dash_clears_one_letter() {
        assert!(catches(&["/EHsc-"]));
        assert!(catches(&["-EHs", "/EHsc", "/EHc-"]));
        assert!(!catches(&["-EHs", "/EHs-"]));
    }

    #[test]
    fn no_eh_option_does_not_unwind() {
        assert!(!catches(&[]));
        assert!(!catches(&["-O1", "-std:c++20"]));
    }

    #[test]
    fn eh_a_ignores_c() {
        assert!(catches(&["/EHa"]));
        assert!(catches(&["/EHac"]));
        assert!(catches(&["-EHs", "/EHsc", "/EHa"]));
        // clang-cl lets `s` after `a` bring `c` back into force, and `a`
        // clears `s`, so clearing `a` leaves no exception handling.
        assert!(!catches(&["/EHac", "/EHs"]));
        assert!(!catches(&["-EHs", "/EHa", "/EHa-"]));
        assert!(catches(&["/EHa", "/EHs-"]));
    }

    #[test]
    fn gx_is_eh_sc_where_it_stands() {
        assert!(!catches(&["/GX"]));
        assert!(!catches(&["-EHs", "/GX"]));
        assert!(!catches(&["/GX", "/GX-"]));
        assert!(!catches(&["-EHs", "/GX-"]));
        assert!(catches(&["/GX", "-EHs", "/EHc-"]));
    }

    #[test]
    fn cl_comes_before_the_command_line_and_cl_after_it() {
        assert!(!run_catches(Some("/EHsc"), &["-EHs"], None));
        assert!(!run_catches(None, &["-EHs"], Some("/EHsc")));
        assert!(run_catches(Some("/EHsc"), &["-EHs"], Some("/EHc-")));
        assert!(run_catches(Some("/EHc-"), &["-EHs"], None));
        assert!(run_catches(None, &["-EHs", "/EHsc"], Some("/EHc-")));
        assert!(!run_catches(Some("/EHc-"), &["-EHs", "/EHsc"], None));
        // A variable can hold several options.
        assert!(!run_catches(Some("/nologo /EHsc"), &["-EHs"], None));
        assert!(!run_catches(None, &["-EHs"], Some("/nologo  /EHsc /O2")));
        assert!(run_catches(Some(""), &["-EHs"], Some("")));
    }

    #[test]
    fn only_exception_options_are_recognised() {
        for arg in ["-EHs", "/EHsc", "/EHc-", "/GX", "/GX-"] {
            assert!(ExceptionModel::is_exception_option(arg), "{arg}");
        }
        for arg in ["-O1", "-std:c++20", "EHs", "-DEH=1", "/Gy"] {
            assert!(!ExceptionModel::is_exception_option(arg), "{arg}");
        }
    }
}
