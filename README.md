<p align="center">
  <img src="banner.svg" alt="mongot-decaf: all the search, none of the Java" width="100%">
</p>

# mongot-decaf

**All the search. None of the Java.**

`mongot` is the process that powers MongoDB Search. It runs alongside `mongod`, keeps search indexes in sync with your data, and answers search queries. It is also written in Java, so it brings a JVM with it.

`mongot-decaf` is a reimplementation in Rust. The goal is the same job with no JVM to ship, no heap to tune and no garbage collector to wait for.

> **Status:** this is a proof of concept created by Jeroen Vervaeke. It is not an official MongoDB product, and it is not affiliated with or endorsed by MongoDB, Inc. It is not ready for production, or for mornings.
>
> It is still under MongoDB's license for mongot Community, the SSPL. See [License](#license).

## Benchmarks

[mongot-decaf-benchmark](https://github.com/jeroenvervaeke/mongot-decaf-benchmark) compares the speed and resource use of `mongot-decaf` with the official Java `mongot`. It holds the results, the method and the script to run the comparison yourself.

## License

`mongot-decaf` is derived from [mongot Community](https://github.com/mongodb/mongot), the source-available edition of `mongot`. Because of that, it is licensed under the same terms as mongot Community: the [Server Side Public License, version 1](LICENSE) (SSPL). The SSPL is not an OSI-approved open-source license. Section 13 of the SSPL adds a condition for offering the software as a service: "If you make the functionality of the Program or a modified version available to third parties as a service, you must make the Service Source Code available via network download to everyone at no charge, under the terms of this License." Read section 13 of [LICENSE](LICENSE) for what counts as a service and what the Service Source Code includes.

---

<sub>MongoDB is a trademark of MongoDB, Inc.</sub>
