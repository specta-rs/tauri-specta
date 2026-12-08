use std::{borrow::Cow, collections::HashSet, fmt, sync::Arc};

use std::future::Future;

use specta::Type;
use specta::{
    Types,
    datatype::{DataType, Deprecated, Reference},
};
use tauri::{
    Runtime,
    ipc::{CommandScope, GlobalScope, Invoke, ScopeObject},
};

/// A command as seen by the binding exporters.
///
/// Produced by `collect_commands!` and exposed through
/// [`BuilderConfiguration::commands`](crate::BuilderConfiguration::commands).
#[derive(Debug, Clone)]
pub struct Command {
    /// The command name Tauri's invoke handler accepts, after
    /// `#[tauri::command(rename = "...")]`. The plugin prefix is added at export time.
    pub name: Cow<'static, str>,
    /// The Rust identifier the frontend accessor is derived from.
    pub accessor: Cow<'static, str>,
    /// The arguments the frontend sends, in declaration order.
    pub args: Vec<CommandArg>,
    /// The command result, or `None` when it resolves to `void`.
    pub result: Option<DataType>,
    /// Rust-doc comments on the command.
    pub docs: Cow<'static, str>,
    /// Rust deprecation metadata on the command.
    pub deprecated: Option<Deprecated>,
}

/// A frontend-visible command argument.
#[derive(Debug, Clone)]
pub struct CommandArg {
    /// The key Tauri reads this argument from, after `rename_all`.
    pub name: Cow<'static, str>,
    /// The frontend type of the argument.
    pub ty: DataType,
}

/// The invoke handler type Tauri's `Builder::invoke_handler` accepts.
#[doc(hidden)]
pub type InvokeHandler<R> = dyn Fn(Invoke<R>) -> bool + Send + Sync + 'static;

/// Type-erased collector used by [`Commands`] to register command metadata.
///
/// A collection runs its collector once, against the [`Types`] registry it is exported
/// with, and gets the registered commands back in registration order.
#[doc(hidden)]
pub type CommandTypeCollector = dyn Fn(&mut Types) -> Vec<Command> + Send + Sync + 'static;

/// A wrapper around the output of the `collect_commands` macro.
///
/// This acts to seal the implementation details of the macro. The fields are private so
/// the macro, and crates that recombine collections, go through the hidden
/// [`internal`](crate::internal) helpers instead.
///
/// ```compile_fail
/// # use tauri::test::MockRuntime;
/// use tauri_specta::Commands;
///
/// fn split<R: tauri::Runtime>(commands: Commands<R>) {
///     let _ = commands.0;
/// }
/// ```
pub struct Commands<R: Runtime>(
    // Bounds copied from `tauri::Builder::invoke_handler`.
    Arc<InvokeHandler<R>>,
    Arc<CommandTypeCollector>,
);

impl<R: Runtime> Commands<R> {
    pub(crate) fn new(
        handler: Arc<InvokeHandler<R>>,
        collector: Arc<CommandTypeCollector>,
    ) -> Self {
        Self(handler, collector)
    }

    /// Split the collection into its invoke handler and type collector.
    pub(crate) fn into_parts(self) -> (Arc<InvokeHandler<R>>, Arc<CommandTypeCollector>) {
        (self.0, self.1)
    }

    /// The invoke handler registered with Tauri.
    pub(crate) fn handler(&self) -> &Arc<InvokeHandler<R>> {
        &self.0
    }

    /// Run the type collector against `types`, returning the registered commands.
    pub(crate) fn collect(&self, types: &mut Types) -> Vec<Command> {
        (self.1)(types)
    }
}

impl<R: Runtime> fmt::Debug for Commands<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Commands").finish()
    }
}

impl<R: Runtime> Default for Commands<R> {
    fn default() -> Self {
        Self::new(
            Arc::new(tauri::generate_handler![]),
            Arc::new(|_: &mut Types| Vec::new()),
        )
    }
}

impl<R: Runtime> Clone for Commands<R> {
    fn clone(&self) -> Self {
        Self::new(self.0.clone(), self.1.clone())
    }
}

/// The first command name registered more than once, if any.
///
/// Checked when commands are registered rather than when bindings are exported, so the
/// mistake is caught in release builds too — `export` is usually `#[cfg(debug_assertions)]`.
/// Collisions between *differently* named commands are a separate, export-time check,
/// because the accessor they share depends on the final `function_casing`.
pub(crate) fn duplicate_command_name(commands: &[Command]) -> Option<&str> {
    let mut seen = HashSet::with_capacity(commands.len());
    for command in commands {
        if !seen.insert(command.name.as_ref()) {
            return Some(command.name.as_ref());
        }
    }
    None
}

/// A `Type::definition` function, whose address identifies identical definitions.
type DefinitionFn = fn(&mut Types) -> DataType;

/// One definition memoised for the rest of a collection.
type CachedDefinition = (DefinitionFn, DataType);

/// Resolves the argument and result types of one command collection.
///
/// Commands in a collection routinely share argument and result types, and
/// `Type::definition` builds and registers a fresh [`DataType`] every time it runs.
/// Resolve each definition once and hand out clones instead.
///
/// The memo is keyed by the address of the definition function rather than a type:
/// identical addresses mean identical code, so identical results, and it avoids
/// `TypeId`'s `'static` bound, which borrowed argument types such as `&str` do not meet.
/// Two monomorphisations that produce different code simply get different entries.
pub struct CommandCollector<'a> {
    types: &'a mut Types,
    definitions: Vec<CachedDefinition>,
    resolved: usize,
}

/// Definitions resolved before the memo starts.
///
/// A collection with a handful of commands repeats too few definitions to pay for the
/// cache, and the cache itself allocates, so the small case runs without one.
const MEMO_AFTER: usize = 32;

impl<'a> CommandCollector<'a> {
    /// Start a collection that registers its types in `types`.
    pub fn new(types: &'a mut Types) -> Self {
        Self {
            types,
            definitions: Vec::new(),
            resolved: 0,
        }
    }

    /// The registry the collection is registering into.
    pub fn types(&self) -> &Types {
        self.types
    }

    /// Resolve `T`'s definition, reusing an identical one from earlier in the collection.
    ///
    /// The compiler warns that equal function pointers need not mean the same function. Here
    /// that is the point: identical code produces identical definitions, and a type that
    /// happens to get a distinct pointer for the same code only misses the cache.
    #[allow(unpredictable_function_pointer_comparisons)]
    fn definition<T: Type>(&mut self) -> DataType {
        let definition: DefinitionFn = T::definition;
        if self.resolved >= MEMO_AFTER
            && let Some((_, cached)) = self
                .definitions
                .iter()
                .find(|(cached, _)| *cached == definition)
        {
            return cached.clone();
        }
        let resolved = definition(self.types);
        self.resolved += 1;
        if self.resolved >= MEMO_AFTER {
            self.definitions.push((definition, resolved.clone()));
        }
        resolved
    }
}

/// A Tauri command whose frontend types are inferred from its Rust signature.
///
/// Implemented for function references that Tauri's `#[tauri::command]` macro accepts,
/// so commands only need `#[tauri::command]`. Every argument the frontend sends, and
/// the result, must implement `specta::Type`, and a command may take at most sixteen
/// arguments. The marker parameter keeps the argument-count and result-kind
/// implementations from overlapping.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this function cannot be collected as a Tauri command",
    label = "not a supported command signature",
    note = "commands may take at most sixteen arguments",
    note = "commands must be free functions whose argument and result types implement `specta::Type`"
)]
pub trait CommandSignature<TMarker> {
    /// The command's argument tuple.
    type Args;
    /// Marker types selecting an argument implementation per position.
    type ArgMarkers;
    /// The command's declared result type.
    type Result;
    /// Marker selecting a synchronous or asynchronous result implementation.
    type ResultMarker;

    /// Convert the command into binding metadata using Tauri's command metadata.
    fn into_command(
        self,
        metadata: tauri::ipc::CommandMetadata,
        accessor: &'static str,
        collector: &mut CommandCollector<'_>,
    ) -> Command
    where
        Self::Args: CommandArguments<Self::ArgMarkers>,
        Self::Result: CommandResult<Self::ResultMarker>;
}

/// All of a command's arguments, as a tuple.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "one or more Tauri command arguments cannot be exported by specta",
    note = "derive or implement `specta::Type` for every argument the frontend sends",
    note = "`State`, `AppHandle`, `Window`, `Webview`, `WebviewWindow`, `CommandScope` and `GlobalScope` are injected by Tauri and are not sent from the frontend"
)]
pub trait CommandArguments<TMarker> {
    /// Resolve every argument in declaration order, returning the ones the frontend sends.
    ///
    /// `names` holds Tauri's IPC key for each argument, injected ones included, so it is
    /// zipped positionally. Every argument is still visited in declaration order, so the
    /// collected `Types` keeps the first-occurrence order of the command signature.
    fn push_arguments(
        names: &'static [&'static str],
        collector: &mut CommandCollector<'_>,
    ) -> Vec<CommandArg>;
}

/// A single command argument.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be exported as a Tauri command argument",
    label = "this argument is missing `specta::Type`",
    note = "derive or implement `specta::Type` for `{Self}`",
    note = "if Tauri injects this argument instead of reading it from the invoke payload, please report it: tauri-specta does not know about it"
)]
pub trait CommandArgument<TMarker> {
    /// `None` when Tauri injects the argument rather than sending it from the frontend.
    fn to_datatype(collector: &mut CommandCollector<'_>) -> Option<DataType>;
}

/// Marker for arguments the frontend sends.
#[doc(hidden)]
pub enum SpectaArgumentMarker {}

impl<T: Type> CommandArgument<SpectaArgumentMarker> for T {
    fn to_datatype(collector: &mut CommandCollector<'_>) -> Option<DataType> {
        Some(collector.definition::<T>())
    }
}

/// Marker for arguments Tauri injects.
#[doc(hidden)]
pub enum InjectedArgumentMarker {}

impl<T: Send + Sync + 'static> CommandArgument<InjectedArgumentMarker> for tauri::State<'_, T> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<R: Runtime> CommandArgument<InjectedArgumentMarker> for tauri::AppHandle<R> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<R: Runtime> CommandArgument<InjectedArgumentMarker> for tauri::Window<R> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<R: Runtime> CommandArgument<InjectedArgumentMarker> for tauri::Webview<R> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<R: Runtime> CommandArgument<InjectedArgumentMarker> for tauri::WebviewWindow<R> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<T: ScopeObject> CommandArgument<InjectedArgumentMarker> for CommandScope<T> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

impl<T: ScopeObject> CommandArgument<InjectedArgumentMarker> for GlobalScope<T> {
    fn to_datatype(_: &mut CommandCollector<'_>) -> Option<DataType> {
        None
    }
}

/// A command's declared result type.
///
/// The diagnostic deliberately avoids `{Self}` in its notes. For an `async fn` the
/// failing type is the opaque future, so advice phrased as "implement `specta::Type`
/// for `{Self}`" would ask the author to implement a trait for `impl Future<...>`.
/// The type they actually have to fix is the future's output, which rustc prints
/// after `Output =`.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this command's result cannot be described for the generated bindings",
    label = "needs a `specta::Type` impl",
    note = "add `#[derive(specta::Type)]`, or implement `specta::Type` by hand",
    note = "`serde::Serialize` only lets Tauri send the value; tauri-specta also needs the type's shape to write the bindings",
    note = "for an `async fn`, the type to fix is the one after `Output =`"
)]
pub trait CommandResult<TMarker> {
    /// `None` for a result that is not sent to the frontend (a top-level unit).
    fn to_datatype(collector: &mut CommandCollector<'_>) -> Option<DataType>;
}

/// Marker for a synchronous result.
#[doc(hidden)]
pub enum SpectaResultMarker {}

impl<T: Type> CommandResult<SpectaResultMarker> for T {
    fn to_datatype(collector: &mut CommandCollector<'_>) -> Option<DataType> {
        top_level_unit_as_void(collector.definition::<T>())
    }
}

/// Marker for an `async fn` result, whose value is the future's output.
///
/// A missing `specta::Type` on the awaited output surfaces as
/// `impl Future<Output = T>: CommandResult<_>`, so the diagnostic on
/// [`CommandResult`] is the one that has to explain the fix.
#[doc(hidden)]
pub enum FutureResultMarker {}

impl<F> CommandResult<FutureResultMarker> for F
where
    F: Future,
    F::Output: Type,
{
    fn to_datatype(collector: &mut CommandCollector<'_>) -> Option<DataType> {
        top_level_unit_as_void(collector.definition::<F::Output>())
    }
}

fn top_level_unit_as_void(dt: DataType) -> Option<DataType> {
    match &dt {
        DataType::Tuple(tuple) if tuple.elements.is_empty() => None,
        _ => Some(dt),
    }
}

/// Push a resolved argument, unless Tauri injects it or its key is a wildcard.
///
/// The name check runs after the type was resolved, because `Request` is the one
/// wildcard argument the frontend sees and it is only recognisable through `types`.
fn push_argument(
    args: &mut Vec<CommandArg>,
    name: &'static str,
    ty: Option<DataType>,
    types: &Types,
) {
    let Some(ty) = ty else {
        return;
    };
    let name = if !name.is_empty() {
        name
    } else if let DataType::Reference(Reference::Named(reference)) = &ty
        && types.get(reference).is_some_and(|ndt| {
            ndt.name == "TAURI_REQUEST" && ndt.module_path.starts_with("tauri::")
        })
    {
        // Tauri supplies the whole request regardless of the argument pattern.
        // This is a frontend parameter name, not a key in the IPC payload.
        "request"
    } else {
        return;
    };
    args.push(CommandArg {
        name: Cow::Borrowed(name),
        ty,
    });
}

fn command_from_parts(
    metadata: tauri::ipc::CommandMetadata,
    accessor: &'static str,
    args: Vec<CommandArg>,
    result: Option<DataType>,
) -> Command {
    Command {
        name: Cow::Borrowed(metadata.name),
        accessor: Cow::Borrowed(accessor),
        args,
        result,
        docs: Cow::Borrowed(metadata.docs),
        deprecated: metadata.deprecated.map(|deprecated| {
            let mut out = Deprecated::new();
            out.note = deprecated.note.map(Cow::Borrowed);
            out.since = deprecated.since.map(Cow::Borrowed);
            out
        }),
    }
}

macro_rules! impl_command_signature {
    () => {
        impl CommandArguments<()> for () {
            fn push_arguments(
                _: &'static [&'static str],
                _: &mut CommandCollector<'_>,
            ) -> Vec<CommandArg> {
                // A unit signature has no arguments, so the empty vector never allocates.
                Vec::new()
            }
        }

        impl<F, TResult, TResultMarker> CommandSignature<(TResult, TResultMarker)> for F
        where
            for<'a> &'a F: Fn() -> TResult,
        {
            type Args = ();
            type ArgMarkers = ();
            type Result = TResult;
            type ResultMarker = TResultMarker;

            fn into_command(
                self,
                metadata: tauri::ipc::CommandMetadata,
                accessor: &'static str,
                collector: &mut CommandCollector<'_>,
            ) -> Command
            where
                Self::Args: CommandArguments<Self::ArgMarkers>,
                Self::Result: CommandResult<Self::ResultMarker>,
            {
                let _ = self;
                let args = Self::Args::push_arguments(metadata.arguments, collector);
                let result = Self::Result::to_datatype(collector);
                command_from_parts(metadata, accessor, args, result)
            }
        }
    };
    ($($ty:ident : $marker:ident),+) => {
        impl<$($ty, $marker),+> CommandArguments<($($marker,)+)> for ($($ty,)+)
        where
            $($ty: CommandArgument<$marker>,)+
        {
            fn push_arguments(
                names: &'static [&'static str],
                collector: &mut CommandCollector<'_>,
            ) -> Vec<CommandArg> {
                let mut names = names.iter().copied();
                let mut args = Vec::with_capacity(names.len());
                $(
                    // Resolving registers the type, so every argument is resolved even if
                    // `names` runs out; only the arguments Tauri names can be pushed.
                    let ty = $ty::to_datatype(collector);
                    if let Some(name) = names.next() {
                        push_argument(&mut args, name, ty, collector.types());
                    }
                )+
                // A skipped injected or wildcard argument leaves the reservation short.
                // Drop the spare slots so the builder does not retain them forever.
                args.shrink_to_fit();
                args
            }
        }

        impl<F, TResult, TResultMarker, $($ty, $marker),+>
            CommandSignature<($($ty, $marker,)+ TResult, TResultMarker)> for F
        where
            for<'a> &'a F: Fn($($ty),+) -> TResult,
        {
            type Args = ($($ty,)+);
            type ArgMarkers = ($($marker,)+);
            type Result = TResult;
            type ResultMarker = TResultMarker;

            fn into_command(
                self,
                metadata: tauri::ipc::CommandMetadata,
                accessor: &'static str,
                collector: &mut CommandCollector<'_>,
            ) -> Command
            where
                Self::Args: CommandArguments<Self::ArgMarkers>,
                Self::Result: CommandResult<Self::ResultMarker>,
            {
                let _ = self;
                let args = Self::Args::push_arguments(metadata.arguments, collector);
                let result = Self::Result::to_datatype(collector);
                command_from_parts(metadata, accessor, args, result)
            }
        }
    };
}

impl_command_signature!();
impl_command_signature!(T1: M1);
impl_command_signature!(T1: M1, T2: M2);
impl_command_signature!(T1: M1, T2: M2, T3: M3);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11, T12: M12);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11, T12: M12, T13: M13);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11, T12: M12, T13: M13, T14: M14);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11, T12: M12, T13: M13, T14: M14, T15: M15);
impl_command_signature!(T1: M1, T2: M2, T3: M3, T4: M4, T5: M5, T6: M6, T7: M7, T8: M8, T9: M9, T10: M10, T11: M11, T12: M12, T13: M13, T14: M14, T15: M15, T16: M16);

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use specta::datatype::Primitive;

    use super::*;

    static DEFINITIONS: AtomicUsize = AtomicUsize::new(0);

    struct Counted;

    impl Type for Counted {
        fn definition(_: &mut Types) -> DataType {
            DEFINITIONS.fetch_add(1, Ordering::Relaxed);
            DataType::Primitive(Primitive::i32)
        }
    }

    struct Other;

    impl Type for Other {
        fn definition(_: &mut Types) -> DataType {
            DataType::Primitive(Primitive::u32)
        }
    }

    #[test]
    fn memo_reuses_an_identical_definition() {
        DEFINITIONS.store(0, Ordering::Relaxed);
        let mut types = Types::default();
        // Start past the warm-up: the memo is deliberately off for small collections.
        let mut collector = CommandCollector {
            types: &mut types,
            definitions: Vec::new(),
            resolved: MEMO_AFTER,
        };

        let first = collector.definition::<Counted>();
        let second = collector.definition::<Counted>();
        let other = collector.definition::<Other>();

        assert_eq!(first, second);
        assert_eq!(other, DataType::Primitive(Primitive::u32));
        assert_eq!(DEFINITIONS.load(Ordering::Relaxed), 1);
    }
}
