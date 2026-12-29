# Data from other projects in this directory

The analyzers give the output of Lucene 10.4 because they read Lucene's own data. Every file below
is embedded in the binary, so its notice ships with it. The files are the ones of the reference
build (Lucene 10.4.0 jars, ICU4J 77.1, Temurin 21.0.11), unchanged unless "derived" says how.

`DumpDictionaries.java` lists the words of the Lucene and Morfologik dictionaries, and the test
`analysis::dictionary::tests::write_a_dictionary` writes such a list as an `.fst` file.

| Files | From | Licence |
|---|---|---|
| `stop_words.txt`, `ascii_folding.txt`, `stemmers.txt`, `stock_analyzers.txt`, `indic_normalization.txt`, `greek_stemmer.txt`, `brazilian_stemmer.txt` | derived from lucene-analysis-common: stop word files, and tables written out of its Java sources | Apache-2.0, see `LUCENE-LICENSE.txt` and `LUCENE-NOTICE.txt`; the Snowball stop word lists are BSD-3-Clause (Snowball), as the notice says |
| `tokenizer/*.tables`, `char_filter/` | derived by `tokenizer/Dump.java` and `char_filter/entities.py` from the JFlex scanners in lucene-core and lucene-analysis-common | Apache-2.0; the grammars use Unicode data and the IANA top level domain list |
| `normalization/*.txt` | derived by `normalization/Dump.java` from ICU4J's NFKC_Casefold data and lucene-analysis-icu's `utr30.nrm` | Unicode License v3 (ICU), see `normalization/UNICODE-LICENSE.txt`, Apache-2.0 (Lucene) |
| `kstem/` | word lists of, and rules (`endings.txt`) after, Lucene's KStemmer sources | BSD-3-Clause, Center for Intelligent Information Retrieval, University of Massachusetts Amherst, see `kstem/LICENSE.txt` |
| `phonetic/dmrules.txt` | commons-codec 1.23.0 | Apache-2.0 |
| `stempel/stemmer_20000.tbl` | lucene-analysis-stempel | Apache-2.0; built with the BSD-licensed Egothor stemmer, see `LUCENE-NOTICE.txt` |
| `smartcn/` | lucene-analysis-smartcn; `words.fst` and `pairs.fst` derived from its `coredict.mem` and `bigramdict.mem` | Apache-2.0; provided by Xiaoping Gao, copyright 2009 www.imdict.net, see `LUCENE-NOTICE.txt` |
| `kuromoji/` | lucene-analysis-kuromoji (`words.fst` derived from its FST), built from mecab-ipadic-2.7.0-20070801 | NAIST and ICOT terms, in full in `LUCENE-NOTICE.txt` |
| `nori/` | lucene-analysis-nori (`words.fst` derived from its FST), built from mecab-ko-dic-2.1.1-20180720 | Apache-2.0: the jar is, and so is mecab-ko-dic, whose archive has the licence as `COPYING` |
| `morfologik/polish.fst`, `morfologik/polish.lemmas` | derived from `polish.dict` of morfologik-polish 2.1.9 (PoliMorf) | BSD-2-Clause, see `morfologik/polish.LICENSE.txt` |
| `morfologik/ukrainian.fst`, `morfologik/ukrainian.lemmas` | derived from `ukrainian.dict` of morfologik-ukrainian-search 4.9.1 (dict_uk) | Apache-2.0 by the jar, see `morfologik/ukrainian.README.txt`, and its POM. The dict_uk project gives its source data out under CC BY-NC-SA 4.0 and says that its derivatives have licences of their own |
| `morfologik/ukrainian_mapping.txt` | derived from lucene-analysis-morfologik's `UkrainianMorfologikAnalyzer` | Apache-2.0 |
| `thai/words.fst` and, not embedded, its words in `thai/words.txt` | derived from `thai_dict` of OpenJDK 21, module jdk.localedata: its words, as a list | permission notice of the Royal Institute and NECTEC, see `thai/thaidict.md` |
