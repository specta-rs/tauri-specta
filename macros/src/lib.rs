#![doc(
    html_logo_url = "https://github.com/specta-rs/tauri-specta/raw/main/.github/logo.png",
    html_favicon_url = "https://github.com/specta-rs/tauri-specta/raw/main/.github/logo.png"
)]

use heck::ToKebabCase;
use proc_macro2::Span;
use quote::{quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Ident, LitStr, Path, PathArguments, Token,
    ext::IdentExt,
    parse::{Parse, ParseStream},
    parse_macro_input, parse_quote,
    punctuated::Punctuated,
};

/// Collect commands and their types.
///
/// This is a combination of Tauri's `generate_handler!` and Tauri's command
/// introspection, returning `tauri_specta::Commands` for `Builder::commands`.
///
/// Commands only need `#[tauri::command]`; `#[specta::specta]` is not required. The
/// argument and result types come from the command's Rust signature, so anything the
/// frontend sends must implement `specta::Type`.
///
/// A `#[deprecated]` command is referenced by value to infer its signature, which the
/// `deprecated` lint reports at the call site. Add `#[allow(deprecated)]` where you call
/// this macro, or on the command entry, if your crate denies that lint.
///
/// Each entry accepts outer attributes, which are applied to both the Tauri handler and
/// the metadata collection. That is how a command is compiled only on some platforms:
///
/// ```rust,ignore
/// collect_commands![
///     greet,
///     #[cfg(desktop)]
///     tray_menu,
/// ]
/// ```
#[proc_macro]
pub fn collect_commands(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let commands =
        parse_macro_input!(input with Punctuated::<CommandEntry, Token![,]>::parse_terminated);

    // Keep collector locals separate from unqualified command paths at the call site.
    let types = Ident::new("types", Span::mixed_site());
    let collected = Ident::new("collected", Span::mixed_site());
    let collector = Ident::new("collector", Span::mixed_site());
    let mut handlers = Vec::new();
    let mut inferences = Vec::new();
    // An upper bound: an attribute can disable an entry in both places, which leaves the
    // vector short rather than growing it while the commands are pushed.
    let command_count = commands.len();

    for entry in &commands {
        let command = &entry.path;
        let attrs = &entry.attrs;
        let stripped = strip_path_generics(command);
        let accessor = command
            .segments
            .last()
            .map(|segment| segment.ident.unraw().to_string())
            .unwrap_or_default();

        handlers.push(quote!(#(#attrs)* #stripped));
        let span = command
            .segments
            .last()
            .map_or_else(Span::call_site, |segment| segment.ident.span());
        let call = quote_spanned! {span=>
            ::tauri_specta::internal::CommandSignature::into_command(
                #command,
                ::tauri::command_metadata!(#stripped),
                #accessor,
                &mut #collector,
            )
        };
        inferences.push(quote! {
            #(#attrs)*
            #collected.push(#call);
        });
    }

    quote! {
        ::tauri_specta::internal::command(
            ::tauri::generate_handler![#(#handlers),*],
            |#[allow(unused_variables)] #types: &mut ::specta::Types| {
                #[allow(unused_mut)]
                let mut #collected = ::std::vec::Vec::with_capacity(#command_count);
                #[allow(unused_mut)]
                let mut #collector = ::tauri_specta::internal::CommandCollector::new(#types);
                #(#inferences)*
                #collected
            },
        )
    }
    .into()
}

/// One command entry: optional outer attributes and the command's path.
struct CommandEntry {
    attrs: Vec<Attribute>,
    path: Path,
}

impl Parse for CommandEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Ok(Self {
            attrs: input.call(Attribute::parse_outer)?,
            path: input.parse()?,
        })
    }
}

/// Remove `::<...>` so the path can be passed to Tauri's handler and metadata macros,
/// neither of which accepts generics.
fn strip_path_generics(path: &Path) -> Path {
    let mut path = path.clone();
    for segment in &mut path.segments {
        segment.arguments = PathArguments::None;
    }
    path
}

/// The characters Tauri allows in an event name.
///
/// Tauri validates the name in `EventName::new` before emitting or listening, using
/// `char::is_alphanumeric` plus `-`, `/`, `:` and `_`.
fn is_valid_event_name_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '-' | '/' | ':' | '_')
}

/// Read the optional `event_name` override from `#[tauri_specta(event_name = "...")]`.
///
/// Parsing the one option the derive has by hand keeps `darling` — and the extra crates
/// and proc macro it compiles — out of every user's build.
fn parse_event_name(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut event_name = None;

    for attr in attrs {
        if !attr.path().is_ident("tauri_specta") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("event_name") {
                let value: LitStr = meta.value()?.parse()?;
                event_name = Some(value.value());
                Ok(())
            } else {
                Err(meta.error("unknown `tauri_specta` option, expected `event_name`"))
            }
        })?;
    }

    Ok(event_name)
}

#[proc_macro_derive(Event, attributes(tauri_specta))]
pub fn derive_type(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    if let Data::Union(union) = &ast.data {
        return syn::Error::new(
            union.union_token.span,
            "`Event` can only be derived for a struct or an enum",
        )
        .to_compile_error()
        .into();
    }

    let event_name = match parse_event_name(&ast.attrs) {
        Ok(event_name) => event_name,
        Err(error) => return error.to_compile_error().into(),
    };

    let crate_ref = quote!(tauri_specta);
    let ident = &ast.ident;
    let mut generics = ast.generics.clone();

    let name_str_value = match event_name {
        Some(name_from_attr) => name_from_attr,
        None => ident.unraw().to_string().to_kebab_case(),
    };

    // Tauri rejects an event name containing anything other than alphanumeric
    // characters, `-`, `/`, `:` and `_` when the event is emitted or listened to, so a
    // name that can never cross the IPC boundary should fail here instead of at runtime.
    if let Some(character) = name_str_value
        .chars()
        .find(|character| !is_valid_event_name_character(*character))
    {
        let message = format!(
            "event name {name_str_value:?} contains {character:?}, which Tauri does not allow in an event name. Use only alphanumeric characters, `-`, `/`, `:` and `_`."
        );
        return syn::Error::new(ident.span(), message)
            .to_compile_error()
            .into();
    }

    let name_lit = LitStr::new(&name_str_value, ident.span());

    if !generics.params.is_empty() {
        generics
            .make_where_clause()
            .predicates
            .push(parse_quote!(Self: #crate_ref::internal::Type + 'static));
    }
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();

    quote! {
        #[automatically_derived]
        impl #impl_generics #crate_ref::Event for #ident #type_generics #where_clause {
            const NAME: &'static str = #name_lit;
        }
    }
    .into()
}
