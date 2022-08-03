use anyhow::Result;
use deqp_runner::mock_skqp::{mock_skqp, MockSkqp};
use deqp_runner::skqp_command::{SkqpCommand, SkqpRunConfig, SkqpTomlConfig};
use deqp_runner::{parallel_test, process_results, CommandLineRunOptions, TestConfiguration};
use std::path::PathBuf;
use structopt::StructOpt;

#[derive(Debug, StructOpt)]
#[structopt(
    author = "Helen Koike <helen.koike@collabora.com>",
    about = "Runs skqp"
)]
struct Opts {
    #[structopt(subcommand)]
    subcmd: SubCommand,
}

#[derive(Debug, StructOpt)]
#[allow(clippy::large_enum_variant)]
enum SubCommand {
    #[structopt(name = "run")]
    Run(Run),

    #[structopt(
        name = "mock-skqp",
        help = "skqp-runner internal mock skqp binary for testing"
    )]
    MockSkqp(MockSkqp),
}

#[derive(Debug, StructOpt)]
pub struct Run {
    #[structopt(long, help = "path to skqp binary")]
    skqp: PathBuf,

    #[structopt(flatten)]
    pub common: CommandLineRunOptions,

    #[structopt(flatten)]
    pub skqp_config: SkqpRunConfig,

    #[structopt(
        long,
        help = "path to skqp rendertests.txt",
        required_unless("caselist-unittests")
    )]
    caselist_rendertests: Option<PathBuf>,

    #[structopt(
        long,
        help = "path to skqp unittests.txt",
        required_unless("caselist-rendertests")
    )]
    caselist_unittests: Option<PathBuf>,
}

fn main() -> Result<()> {
    let opts = Opts::from_args();

    match opts.subcmd {
        SubCommand::Run(run) => {
            run.common.setup()?;

            let config = SkqpTomlConfig {
                skqp: run.skqp.clone(),
                sub_config: run.common.sub_config.clone(),
                skqp_config: run.skqp_config,
                caselist_rendertests: run.caselist_rendertests,
                caselist_unittests: run.caselist_unittests,
            };

            let skqp = SkqpCommand {
                skqp: run.skqp.clone(),
                config: TestConfiguration::from_cli(&run.common)?,
                skqp_folder: config.skqp_config.skqp_folder.clone(),
            };
            let results = parallel_test(std::io::stdout(), config.test_groups(&skqp, &[])?)?;
            process_results(&results, &run.common.output_dir, run.common.summary_limit)?;
        }

        SubCommand::MockSkqp(mock) => {
            stderrlog::new().module(module_path!()).init().unwrap();

            mock_skqp(&mock)?;
        }
    }

    Ok(())
}
