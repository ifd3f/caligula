use std::{path::Path, process::exit, sync::Arc, time::Duration};

use indicatif::{ProgressBar, ProgressStyle};
use inquire::{Confirm, Select, Text};

use crate::{
    codec::{
        compression::CompressionFormat,
        hash::{
            FileHashInfo, HashAlg, find_hash_in_standard_files, find_hash_in_user_file,
            parse_hash_input,
        },
    },
    facade::{
        Orchestrator, OrchestratorExt,
        workflow::{WorkflowState, hash::HashWorkflow},
    },
    tui::cli::{BurnArgs, HashArg, HashOf},
    util::runtime::RemoteSpawn,
};

const REFRESH_PERIOD: Duration = Duration::from_millis(250);

#[tracing::instrument(skip_all, fields(cf))]
pub fn ask_hash(
    runtime: impl RemoteSpawn,
    orc: Arc<impl Orchestrator<HashWorkflow> + Send + Sync + 'static>,
    args: &BurnArgs,
    cf: CompressionFormat,
) -> anyhow::Result<Option<FileHashInfo>> {
    let hash_params = match (&args.hash, &args.hash_file) {
        (_, Some(hash_file)) => {
            let compressed_lookup = find_hash_in_user_file(&args.image, hash_file);
            let raw_lookup = cf
                .uncompressed_path(&args.image)
                .and_then(|path| find_hash_in_user_file(&path, hash_file));
            let detected = compressed_lookup.clone().or_else(|| raw_lookup.clone());
            let Some(_) = detected else {
                eprintln!(
                    "Could not parse {} as a valid hash file!",
                    hash_file.to_string_lossy()
                );
                exit(-1);
            };

            eprintln!(
                "Using user-provided hash file: {}",
                hash_file.to_string_lossy()
            );
            let hasher_compression = ask_hasher_compression(cf, args.hash_of)?;
            let wants_raw = !cf.is_identity() && hasher_compression == cf;
            let (algs, _, expected_hash) = if wants_raw {
                raw_lookup.or(compressed_lookup)
            } else {
                compressed_lookup.or(raw_lookup)
            }
            .expect("one of the lookups succeeded earlier");
            Some(BeginHashParams {
                expected_hash,
                alg: ask_alg(&algs)?,
                hasher_compression,
            })
        }
        (HashArg::Skip, _) => None,
        (HashArg::Ask, _) => {
            let compressed_lookup = find_hash_in_standard_files(&args.image);
            let raw_lookup = cf
                .uncompressed_path(&args.image)
                .and_then(|path| find_hash_in_standard_files(&path));
            let detected = compressed_lookup.clone().or_else(|| raw_lookup.clone());
            match detected {
                Some((_, expected_hashfile, _))
                    if Confirm::new(&format!(
                        "Detected hash file {expected_hashfile} in the directory. Do you want to use \
                         it?"
                    ))
                    .with_default(true)
                    .prompt()? =>
                {
                    let hasher_compression = ask_hasher_compression(cf, args.hash_of)?;
                    let wants_raw = !cf.is_identity() && hasher_compression == cf;
                    let (algs, _, expected_hash) = if wants_raw {
                        raw_lookup.or(compressed_lookup)
                    } else {
                        compressed_lookup.or(raw_lookup)
                    }
                    .expect("one of the lookups succeeded earlier");
                    Some(BeginHashParams {
                        expected_hash,
                        alg: ask_alg(&algs)?,
                        hasher_compression,
                    })
                }
                _ => ask_hash_loop(cf)?,
            }
        },
        (HashArg::Hash { alg, expected_hash }, _) => Some(BeginHashParams {
            expected_hash: expected_hash.clone(),
            alg: *alg,
            hasher_compression: ask_hasher_compression(cf, args.hash_of)?,
        }),
    };

    let params = if let Some(p) = hash_params {
        p
    } else {
        return Ok(None);
    };

    let hash_result = do_hashing(runtime, orc, &args.image, &params)?;

    if hash_result.file_hash == params.expected_hash {
        eprintln!("Disk image verified successfully!");
    } else {
        eprintln!("Hash did not match!");
        eprintln!(
            "  Expected: {}",
            base16::encode_lower(&params.expected_hash)
        );
        eprintln!(
            "    Actual: {}",
            base16::encode_lower(&hash_result.file_hash)
        );
        eprintln!("Your disk image may be corrupted!");
        exit(-1);
    }

    Ok(Some(hash_result))
}

#[tracing::instrument]
fn ask_hash_loop(cf: CompressionFormat) -> anyhow::Result<Option<BeginHashParams>> {
    loop {
        match ask_hash_once(cf) {
            Ok(bhp) => {
                return Ok(Some(bhp));
            }
            Err(e) => match e.downcast::<Recoverable>()? {
                Recoverable::AskAgain => {
                    continue;
                }
                Recoverable::Skip => {
                    return Ok(None);
                }
            },
        }
    }
}

#[tracing::instrument]
fn ask_hash_once(cf: CompressionFormat) -> anyhow::Result<BeginHashParams> {
    let input_hash = Text::new("What is the file's hash?")
        .with_help_message(
            "We will guess the hash algorithm from your input. Press ESC or type \"skip\" to skip.",
        )
        .prompt_skippable()?;

    let (algs, hash) = match input_hash.as_deref() {
        None | Some("skip") => Err(Recoverable::Skip)?,
        Some(hash) => match parse_hash_input(hash) {
            Ok(hash) => hash,
            Err(e) => {
                eprintln!("{e}");
                Err(Recoverable::AskAgain)?
            }
        },
    };

    let alg = ask_alg(&algs)?;

    let hasher_compression = ask_hasher_compression(cf, None)?;

    Ok(BeginHashParams {
        expected_hash: hash,
        alg,
        hasher_compression,
    })
}

#[tracing::instrument]
fn ask_alg(algs: &[HashAlg]) -> anyhow::Result<HashAlg> {
    match algs {
        &[] => {
            eprintln!("Could not detect the hash algorithm from your hash!");
            Err(Recoverable::AskAgain)?
        }
        &[only_alg] => {
            eprintln!("Detected {}", only_alg);
            Ok(only_alg)
        }
        multiple => {
            let ans = Select::new("Which algorithm is it?", multiple.into()).prompt_skippable()?;
            if let Some(alg) = ans {
                Ok(alg)
            } else {
                Err(Recoverable::AskAgain)?
            }
        }
    }
}

#[tracing::instrument]
fn ask_hasher_compression(
    cf: CompressionFormat,
    hash_of: Option<HashOf>,
) -> anyhow::Result<CompressionFormat> {
    if cf.is_identity() {
        return Ok(cf);
    }

    let ans = hash_of.map(Ok).unwrap_or_else(|| {
        Select::new(
            "Is the hash calculated from the raw file or the compressed file?",
            vec![HashOf::Raw, HashOf::Compressed],
        )
        .prompt()
    })?;

    Ok(match ans {
        HashOf::Raw => cf,
        HashOf::Compressed => CompressionFormat::Identity,
    })
}

#[tracing::instrument(skip_all, fields(path))]
fn do_hashing(
    runtime: impl RemoteSpawn,
    orc: Arc<impl Orchestrator<HashWorkflow> + Send + Sync + 'static>,
    path: &Path,
    params: &BeginHashParams,
) -> anyhow::Result<FileHashInfo> {
    let wf = HashWorkflow {
        file: path.to_owned(),
        alg: params.alg,
        compression: params.hasher_compression,
    };

    let result = runtime
        .spawn(move || async move { orc.start_workflow_checked(wf).await })
        .blocking_recv()
        .expect("unexpectedly dropped!");

    let w = match result {
        Ok(r) => r,
        Err((_, err)) => Err(err)?,
    };

    let progress_bar = ProgressBar::new(w.borrow().file_size_bytes());
    progress_bar.set_style(
        ProgressStyle::with_template("{bytes:>10} / {total_bytes:<10} ({percent:^3}%) {wide_bar}")
            .unwrap(),
    );

    let hash = loop {
        {
            let _span = tracing::debug_span!("polling hash state").entered();
            let lock = w.borrow();
            if let Some(r) = lock.result() {
                break r.clone();
            }
            let bytes = lock.read_bytes_history().last_datapoint().1;
            tracing::debug!(?bytes, "reached byte position");
            progress_bar.set_position(bytes);
        }

        std::thread::sleep(REFRESH_PERIOD);
    }?;

    Ok(FileHashInfo {
        file_hash: hash.into(),
    })
}

#[derive(Debug)]
struct BeginHashParams {
    expected_hash: Vec<u8>,
    alg: HashAlg,
    hasher_compression: CompressionFormat,
}

/// A signaling error for the outer loop.
#[derive(Debug, thiserror::Error)]
#[error("Recoverable error")]
enum Recoverable {
    AskAgain,
    Skip,
}
