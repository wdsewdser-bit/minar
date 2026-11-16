use std::{path::PathBuf,process::Command};
fn git(args:&[&str])->Option<String>{let out=Command::new("git").args(args).output().ok()?;out.status.success().then(||String::from_utf8_lossy(&out.stdout).trim().to_owned())}
fn main(){
 let mut revision=git(&["rev-parse","HEAD"]).unwrap_or_else(||"unknown".into());
 if git(&["status","--porcelain","--untracked-files=no"]).is_some_and(|s|!s.is_empty()){revision.push_str("-dirty");}
 println!("cargo:rustc-env=HARNESS_BUILD_COMMIT={revision}");
 for name in [Some("HEAD".to_owned()),git(&["symbolic-ref","-q","HEAD"])] .into_iter().flatten(){if let Some(p)=git(&["rev-parse","--git-path",&name]){let path=PathBuf::from(p);println!("cargo:rerun-if-changed={}",path.display());}}
 println!("cargo:rerun-if-changed=build.rs");
}
