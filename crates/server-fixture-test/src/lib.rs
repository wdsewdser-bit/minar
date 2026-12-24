//! Test-only equivalent of the Tokio test attributes used by the server fixture.
use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, punctuated::Punctuated, Expr, ItemFn, Lit, MetaNameValue, Token};

#[proc_macro_attribute]
pub fn test(options: TokenStream, input: TokenStream) -> TokenStream {
    let options = parse_macro_input!(options with Punctuated::<MetaNameValue, Token![,]>::parse_terminated);
    let ItemFn { attrs, vis, sig, block } = parse_macro_input!(input as ItemFn);
    let invalid = |error: syn::Error| error.to_compile_error().into();
    if sig.asyncness.is_none() {
        return invalid(syn::Error::new_spanned(sig, "expected an async fixture test"));
    }
    let mut multi = false;
    let mut workers: Option<syn::LitInt> = None;
    let mut paused = false;
    for option in options {
        if let Expr::Lit(value) = &option.value {
            match (option.path.get_ident().map(ToString::to_string).as_deref(), &value.lit) {
                (Some("flavor"), Lit::Str(v)) if v.value() == "current_thread" => continue,
                (Some("flavor"), Lit::Str(v)) if v.value() == "multi_thread" => {
                    multi = true;
                    continue;
                }
                (Some("worker_threads"), Lit::Int(v)) => {
                    workers = Some(v.clone());
                    continue;
                }
                (Some("start_paused"), Lit::Bool(v)) => {
                    paused = v.value;
                    continue;
                }
                _ => {}
            }
        }
        return invalid(syn::Error::new_spanned(option, "unknown fixture test runtime option"));
    }
    if (!multi && workers.is_some()) || (multi && paused) {
        return invalid(syn::Error::new_spanned(sig, "invalid runtime flavor options"));
    }
    let workers = workers.map_or_else(|| quote!(None), |n| quote!(Some(#n)));
    let mut sig = sig;
    sig.asyncness = None;
    quote! {
        #[test]
        #(#attrs)*
        #vis #sig {
            crate::runtime_bridge::w11_review_tests::run_fixture_test(
                #multi, #workers, #paused, async #block
            )
        }
    }
    .into()
}
