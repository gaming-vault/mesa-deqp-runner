// Copyright (c) 2021 Advanced Micro Devices, Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice (including the next
// paragraph) shall be included in all copies or substantial portions of the
// Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
// THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use log::*;
use regex::Regex;
use roxmltree::Document;
use std::fs::File;
use std::io::prelude::*;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{Duration, Instant};
use timeout_readwrite::TimeoutReader;

use crate::TestCase;

pub fn read_profile_file(piglit_folder: &std::path::Path, profile: &str) -> String {
    // TODO: Don't read no_isolation version: deqp-runner is the one dispatching
    // multiple tests to a single runner. But this requires parsing the shader_test file
    // to determine which ones can run together (see piglit's shader_test.py)
    let meta_no_isol =
        piglit_folder.join(Path::new(profile).with_extension("no_isolation.meta.xml"));
    if meta_no_isol.exists() {
        info!("... using {:?}", meta_no_isol);
        return std::fs::read_to_string(meta_no_isol).unwrap();
    }

    let meta = piglit_folder.join(Path::new(profile).with_extension("meta.xml"));
    if meta.exists() {
        info!("... using {:?}", meta);
        return std::fs::read_to_string(meta).unwrap();
    }

    /* try .no_isolation.xml.gz first */
    let no_isol_compressed =
        piglit_folder.join(Path::new(profile).with_extension("no_isolation.xml.gz"));
    if no_isol_compressed.exists() {
        info!("... using {:?}", no_isol_compressed);
        let file = File::open(no_isol_compressed).unwrap();
        let mut s = String::new();
        GzDecoder::new(file).read_to_string(&mut s).unwrap();
        return s;
    }
    /* then try .no_isolation.xml */
    let no_isol = piglit_folder.join(Path::new(profile).with_extension("no_isolation.xml"));
    if no_isol.exists() {
        info!("... using {:?}", no_isol);
        return std::fs::read_to_string(no_isol).unwrap();
    }
    /* then try .xml.gz */
    let compressed = piglit_folder.join(Path::new(profile).with_extension("xml.gz"));
    if compressed.exists() {
        info!("... using {:?}", compressed);
        let file = File::open(compressed).unwrap();
        let mut s = String::new();
        GzDecoder::new(file).read_to_string(&mut s).unwrap();
        return s;
    }

    let regular = piglit_folder.join(Path::new(profile).with_extension("xml"));
    std::fs::read_to_string(regular).unwrap()
}

fn find_option_value(node: &roxmltree::Node, name: &str) -> Option<String> {
    let nodes: Vec<roxmltree::Node> = node
        .children()
        .filter(|n| n.has_tag_name("option") && n.attribute("name").unwrap() == name)
        .collect();
    match nodes.len() {
        1 => Some(nodes[0].attribute("value").unwrap().to_string()),
        0 => None,
        _ => panic!("Option has more than 1 value ({:?} values)", nodes.len()),
    }
}

pub fn parse_piglit_xml_testlist(
    folder: &Path,
    file_content: &str,
) -> Result<Vec<crate::TestCase>> {
    let doc = Document::parse(&file_content).context("reading caselist")?;

    let re = Regex::new(r"['\[\]]").unwrap();
    let mut tests = Vec::new();

    /* meta profile */
    for test in doc.descendants().filter(|n| n.has_tag_name("Profile")) {
        if let Some(name) = test.text() {
            info!("Found subprofile: {:?}", name);
            let content = read_profile_file(folder, &name);
            for t in parse_piglit_xml_testlist(folder, &content).unwrap() {
                tests.push(t);
            }
        }
    }

    for test in doc.descendants().filter(|n| n.has_tag_name("Test")) {
        /* Replace ',' to avoid conflicts in the csv file */
        let test_name = test.attribute("name").unwrap().replace(",", "-");

        match test.attribute("type") {
            // multi_shader implements the same feature as deqp-runner: grouping test runs in a
            // single process.
            Some("multi_shader") => {
                let nodes: Vec<roxmltree::Node> = test
                    .children()
                    .filter(|n| n.has_tag_name("option") && n.attribute("name").unwrap() == "files")
                    .collect();
                if !nodes.is_empty() {
                    let content = re.replace_all(nodes[0].attribute("value").unwrap(), "");
                    let all: Vec<&str> = content.split(',').collect();

                    let mut args = Vec::new();

                    for a in all {
                        let m = a.trim();
                        if !m.is_empty() {
                            args.push(m.to_string());
                        }
                    }

                    let mut remaining = args.len();
                    let mut i = 0u32;
                    while remaining != 0 {
                        let group_len = usize::min(100, remaining);
                        remaining -= group_len;

                        let mut a = args.split_off(remaining);
                        a.push("-report-subtests".to_string());

                        tests.push(TestCase::Piglit(crate::PiglitTest {
                            name: format!("{}|{}", test_name, i),
                            binary: "shader_runner".to_string(),
                            args: a,
                        }));

                        i += 1;
                    }
                }
            }

            Some(test_type) => {
                if let Some(command) = find_option_value(&test, &"command") {
                    let content = re.replace_all(&command, "");
                    let mut all: Vec<&str> = content.split(',').collect();
                    let binary = all.remove(0);

                    let mut args = Vec::new();

                    if let Some(platforms) = find_option_value(&test, &"require_platforms") {
                        if platforms.find("gbm").is_none() {
                            // Skip the test since it doesn't support gbm
                            continue;
                        }
                    }

                    for a in all {
                        let m = a.trim();
                        if !m.is_empty() {
                            match test_type {
                                "gl_builtin" => args.push(format!("tests/{}", m).to_string()),
                                _ => args.push(m.to_string()),
                            };
                        }
                    }

                    if binary != "glslparsertest" {
                        args.push("-fbo".to_string()); // run_concurrent?
                        args.push("-auto".to_string());
                    }

                    tests.push(TestCase::Piglit(crate::PiglitTest {
                        name: test_name,
                        binary: binary.trim().to_string(),
                        args,
                    }));
                }
            }

            _ => {}
        }
    }

    Ok(tests)
}
