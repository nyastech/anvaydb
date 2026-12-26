# V08b acceptance

- All cases pass.
- For 5,000 seeded answers of a stand-in for the model, what is accepted equals the result
  of an independent check that shares no code with the server, and unsupported suggestions
  are 0: every returned quote is in the text at the place given.
- **There is no benchmark of speed.** The time of an answer is that of the model. Nothing
  runs unless somebody asks, and captures and recalls keep their own limits: V08b-08 and
  V08b-09 show that they go on while calls hang. V08a and V10a are measured again on the
  same commit, since they belong to this phase.
- **How good the proposals of a real model are is not measured,** and no result may claim it.
